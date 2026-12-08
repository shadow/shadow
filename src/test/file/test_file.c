/*
 * The Shadow Simulator
 * See LICENSE for licensing information
 */

// TODO: Implement fwrite

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <glib.h>
#include <libgen.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <termios.h>
#include <unistd.h>

#include "test/test_glib_helpers.h"

#include "test/test_common.h"

#ifndef SYS_faccessat2
#define SYS_faccessat2 439
#endif

// For use in conjunction with g_auto so that the files/dirs will delete themselves on function
// exit.
#define AUTOFILE_NAME_MAXLEN 24
typedef struct {
    int fd;
    char name[AUTOFILE_NAME_MAXLEN];
} AutoDeleteFile;

// Generate a unique file/dir name to avoid race conditions when we are running
// this test multiple times in parallel.
static AutoDeleteFile _create_auto_file() {
    AutoDeleteFile adf = {0};
    assert_nonneg_errno(snprintf(adf.name, AUTOFILE_NAME_MAXLEN, "%s", "autodelete-file-XXXXXX"));
    assert_nonneg_errno(adf.fd = mkstemp(adf.name));
    return adf;
}
static AutoDeleteFile _create_auto_dir() {
    AutoDeleteFile adf = {0};
    assert_nonneg_errno(snprintf(adf.name, AUTOFILE_NAME_MAXLEN, "%s", "autodelete-dir-XXXXXX"));
    assert_nonnull_errno(mkdtemp(adf.name));
    assert_nonneg_errno(adf.fd = open(adf.name, O_RDONLY | O_DIRECTORY));
    return adf;
}
void _delete_auto(AutoDeleteFile* f) {
    if (f) {
        if (f->fd) {
            close(f->fd);
        }
        unlink(f->name);
        rmdir(f->name);
    }
}
// Configure g_auto to delete the auto files and dirs on function exit.
G_DEFINE_AUTO_CLEANUP_CLEAR_FUNC(AutoDeleteFile, _delete_auto);

static void _set_contents(AutoDeleteFile* adf, const char* contents, size_t len) {
    assert_nonneg_errno(write(adf->fd, contents, len));
}

static void _test_open() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    int fd;
    assert_nonneg_errno(fd = open(adf.name, O_RDONLY));
    close(fd); // not testing close yet so don't assert here
}

// `open` specifies that the lowest available fd is returned.
static void _test_open_returns_lowest() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    int fd1, fd2;
    assert_nonneg_errno(fd1 = open(adf.name, O_RDONLY));
    assert_nonneg_errno(fd2 = open(adf.name, O_RDONLY));
    g_assert_cmpint(fd1, <, fd2);
    int fd3;
    assert_nonneg_errno(fd3 = open(adf.name, O_RDONLY));
    g_assert_cmpint(fd2, <, fd3);

    // Close file descriptors and reopen. We should get fd1 again since that
    // will be the lowest-available again. Be careful to close this in between
    // closing the other two to rule out simpler implementations that return the
    // most recently or least recently closed.
    assert_nonneg_errno(close(fd2));
    assert_nonneg_errno(close(fd1));
    assert_nonneg_errno(close(fd3));
    int fd4;
    assert_nonneg_errno(fd4 = open(adf.name, O_RDONLY));
    g_assert_cmpint(fd1, ==, fd4);

    assert_nonneg_errno(close(fd4));
}

static void _test_openat() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    int fd;
    assert_nonneg_errno(fd = openat(AT_FDCWD, adf.name, O_RDONLY));
    close(fd); // not testing close yet so don't assert here
}

static void _test_close() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    int fd;
    assert_nonneg_errno(fd = open(adf.name, O_RDONLY));
    assert_nonneg_errno(close(fd));
}

static void _test_close_nonexistent() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    int fd;
    assert_nonneg_errno(fd = open(adf.name, O_RDONLY));
    assert_nonneg_errno(close(fd));
    g_assert_cmpint(close(fd), ==, -1);
    assert_errno_is(EBADF);
}

static void _test_write() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    const char wbuf[] = "test file write";
    int fd, rv;
    assert_nonneg_errno(fd = open(adf.name, O_WRONLY));
    assert_nonneg_errno(rv = write(fd, wbuf, sizeof(wbuf)));
    g_assert_cmpint(rv, ==, sizeof(wbuf));

    // Position should be updated
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, sizeof(wbuf));

    // check that 0 bytes is allowed
    assert_nonneg_errno(rv = write(fd, "asdf", 0));
    g_assert_cmpint(rv, ==, 0);
    assert_nonneg_errno(close(fd));
}

static void _test_pwrite() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    const char wbuf[] = "test file write";
    int fd, rv;
    assert_nonneg_errno(fd = open(adf.name, O_WRONLY));
    assert_nonneg_errno(rv = pwrite(fd, wbuf, sizeof(wbuf), 0));
    g_assert_cmpint(rv, ==, sizeof(wbuf));

    // Should still be at position 0
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, 0);

    // check that 0 bytes is allowed
    assert_nonneg_errno(rv = write(fd, "asdf", 0));
    g_assert_cmpint(rv, ==, 0);
    assert_nonneg_errno(close(fd));
}

static void _test_writev() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    int fd, rv;

    char buf_1[] = "test ";
    char buf_2[] = "file writev";

    struct iovec iov[3] = {0};
    iov[0].iov_base = buf_1;
    iov[0].iov_len = sizeof(buf_1);
    iov[2].iov_base = buf_2;
    iov[2].iov_len = sizeof(buf_2);

    assert_nonneg_errno(fd = open(adf.name, O_WRONLY));
    assert_nonneg_errno(rv = writev(fd, iov, sizeof(iov) / sizeof(*iov)));
    g_assert_cmpint(rv, ==, sizeof(buf_1) + sizeof(buf_2));

    // position should be updated
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, sizeof(buf_1) + sizeof(buf_2));

    // check that 0 bytes is allowed
    assert_nonneg_errno(rv = writev(fd, iov, 0));
    g_assert_cmpint(rv, ==, 0);

    assert_nonneg_errno(close(fd));
}

static void _test_pwritev() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    int fd, rv;

    char buf_1[] = "test ";
    char buf_2[] = "file writev";

    struct iovec iov[3] = {0};
    iov[0].iov_base = buf_1;
    iov[0].iov_len = sizeof(buf_1);
    iov[2].iov_base = buf_2;
    iov[2].iov_len = sizeof(buf_2);

    assert_nonneg_errno(fd = open(adf.name, O_WRONLY));
    assert_nonneg_errno(rv = pwritev(fd, iov, sizeof(iov) / sizeof(*iov), 0));
    g_assert_cmpint(rv, ==, sizeof(buf_1) + sizeof(buf_2));

    // should still be at position 0
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, 0);

    // check that 0 bytes is allowed
    assert_nonneg_errno(rv = pwritev(fd, iov, 0, 0));
    g_assert_cmpint(rv, ==, 0);

    // writing to a negative offset should be an error
    rv = pwritev(fd, iov, sizeof(iov) / sizeof(*iov), -1);
    g_assert_cmpint(rv, ==, -1);
    assert_errno_is(EINVAL);

    assert_nonneg_errno(close(fd));
}

static void _test_pwritev2() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    int fd, rv;

    char buf_1[] = "test ";
    char buf_2[] = "file writev";

    struct iovec iov[3] = {0};
    iov[0].iov_base = buf_1;
    iov[0].iov_len = sizeof(buf_1);
    iov[2].iov_base = buf_2;
    iov[2].iov_len = sizeof(buf_2);

    assert_nonneg_errno(fd = open(adf.name, O_WRONLY));
    assert_nonneg_errno(rv = pwritev2(fd, iov, sizeof(iov) / sizeof(*iov), 0, 0));
    g_assert_cmpint(rv, ==, sizeof(buf_1) + sizeof(buf_2));

    // should still be at position 0
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, 0);

    // check that 0 bytes is allowed
    assert_nonneg_errno(rv = pwritev2(fd, iov, 0, 0, 0));
    g_assert_cmpint(rv, ==, 0);

    // writing to an offset of -1 should disable the offset
    assert_nonneg_errno(rv = pwritev2(fd, iov, sizeof(iov) / sizeof(*iov), -1, 0));
    g_assert_cmpint(rv, ==, sizeof(buf_1) + sizeof(buf_2));

    // should have updated the position
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, sizeof(buf_1) + sizeof(buf_2));

    // writing to an offset of -2 should be an error
    rv = pwritev(fd, iov, sizeof(iov) / sizeof(*iov), -2);
    g_assert_cmpint(rv, ==, -1);
    assert_errno_is(EINVAL);

    assert_nonneg_errno(close(fd));
}

static void _test_read() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    const char wbuf[] = "test file read";
    char rbuf[sizeof(wbuf)] = {0};
    int fd, rv;
    _set_contents(&adf, wbuf, sizeof(wbuf));
    assert_nonneg_errno(fd = open(adf.name, O_RDONLY));
    assert_nonneg_errno(rv = read(fd, rbuf, sizeof(wbuf)));
    g_assert_cmpint(rv, ==, sizeof(wbuf));
    g_assert_cmpstr(rbuf, ==, wbuf);

    // Position should be updated
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, sizeof(wbuf));

    assert_nonneg_errno(close(fd));
}

static void _test_pread() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    const char wbuf[] = "0123456789";
    char rbuf[sizeof(wbuf)] = {0};
    int fd, rv;
    _set_contents(&adf, wbuf, sizeof(wbuf));
    assert_nonneg_errno(fd = open(adf.name, O_RDONLY));

    assert_nonneg_errno(rv = pread(fd, rbuf, sizeof(wbuf), 0));
    g_assert_cmpint(rv, ==, sizeof(wbuf));
    g_assert_cmpstr(rbuf, ==, wbuf);

    // Should still be at position 0
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, 0);

    // pread from non-zero offset
    memset(rbuf, 0, sizeof(rbuf));
    assert_nonneg_errno(rv = pread(fd, rbuf, 2, 2));
    g_assert_cmpint(rv, ==, 2);
    g_assert_cmpstr(rbuf, ==, "23");

    // Should still be at position 0
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, 0);

    // Seek to end
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_END));
    g_assert_cmpint(rv, ==, sizeof(wbuf));

    // Reading earlier offset should work the same
    memset(rbuf, 0, sizeof(rbuf));
    assert_nonneg_errno(rv = pread(fd, rbuf, 2, 2));
    g_assert_cmpint(rv, ==, 2);
    g_assert_cmpstr(rbuf, ==, "23");

    // Should still be at EOF
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, sizeof(wbuf));

    assert_nonneg_errno(close(fd));
}

static void _test_readv() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    const char wbuf[] = "test file readv";
    int fd, rv;
    _set_contents(&adf, wbuf, sizeof(wbuf));

    // the total buffer size should not be larger than the number of bytes available to read
    char buf_1[5] = {0};
    char buf_2[10] = {0};
    g_assert_cmpint(sizeof(wbuf), >=, sizeof(buf_1) + sizeof(buf_2));

    struct iovec iov[3] = {0};
    iov[0].iov_base = buf_1;
    iov[0].iov_len = sizeof(buf_1);
    iov[2].iov_base = buf_2;
    iov[2].iov_len = sizeof(buf_2);

    assert_nonneg_errno(fd = open(adf.name, O_RDONLY));
    assert_nonneg_errno(rv = readv(fd, iov, sizeof(iov) / sizeof(*iov)));

    g_assert_cmpint(rv, ==, iov[0].iov_len + iov[2].iov_len);
    g_assert_cmpmem(iov[0].iov_base, iov[0].iov_len, wbuf, iov[0].iov_len);
    g_assert_cmpmem(iov[2].iov_base, iov[2].iov_len, wbuf + iov[0].iov_len, iov[2].iov_len);

    // position should be updated
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, iov[0].iov_len + iov[2].iov_len);

    assert_nonneg_errno(close(fd));
}

static void _test_preadv() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    const char wbuf[] = "0123456789";
    int fd, rv;
    _set_contents(&adf, wbuf, sizeof(wbuf));

    // the total buffer size should not be larger than the number of bytes available to read
    char buf_1[4] = {0};
    char buf_2[3] = {0};
    g_assert_cmpint(sizeof(wbuf), >=, sizeof(buf_1) + sizeof(buf_2));

    struct iovec iov[3] = {0};
    iov[0].iov_base = buf_1;
    iov[0].iov_len = sizeof(buf_1);
    iov[2].iov_base = buf_2;
    iov[2].iov_len = sizeof(buf_2);

    assert_nonneg_errno(fd = open(adf.name, O_RDONLY));

    assert_nonneg_errno(rv = preadv(fd, iov, sizeof(iov) / sizeof(*iov), 0));
    g_assert_cmpint(rv, ==, iov[0].iov_len + iov[2].iov_len);
    g_assert_cmpmem(iov[0].iov_base, iov[0].iov_len, wbuf, iov[0].iov_len);
    g_assert_cmpmem(iov[2].iov_base, iov[2].iov_len, wbuf + iov[0].iov_len, iov[2].iov_len);

    // should still be at position 0
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, 0);

    // only read 5 bytes from now on
    iov[0].iov_len = 2;
    iov[2].iov_len = 3;

    // pread from non-zero offset
    memset(buf_1, 0, sizeof(buf_1));
    memset(buf_2, 0, sizeof(buf_2));
    assert_nonneg_errno(rv = preadv(fd, iov, sizeof(iov) / sizeof(*iov), 2));
    g_assert_cmpint(rv, ==, iov[0].iov_len + iov[2].iov_len);
    g_assert_cmpmem(iov[0].iov_base, iov[0].iov_len, "23", 2);
    g_assert_cmpmem(iov[2].iov_base, iov[2].iov_len, "456", 3);

    // should still be at position 0
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, 0);

    // seek to end
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_END));
    g_assert_cmpint(rv, ==, sizeof(wbuf));

    // reading earlier offset should work the same
    memset(buf_1, 0, sizeof(buf_1));
    memset(buf_2, 0, sizeof(buf_2));
    assert_nonneg_errno(rv = preadv(fd, iov, sizeof(iov) / sizeof(*iov), 4));
    g_assert_cmpint(rv, ==, iov[0].iov_len + iov[2].iov_len);
    g_assert_cmpmem(iov[0].iov_base, iov[0].iov_len, "45", 2);
    g_assert_cmpmem(iov[2].iov_base, iov[2].iov_len, "678", 3);

    // should still be at EOF
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, sizeof(wbuf));

    // reading from a negative offset should be an error
    memset(buf_1, 0, sizeof(buf_1));
    memset(buf_2, 0, sizeof(buf_2));
    rv = preadv(fd, iov, sizeof(iov) / sizeof(*iov), -1);
    g_assert_cmpint(rv, ==, -1);
    assert_errno_is(EINVAL);

    assert_nonneg_errno(close(fd));
}

static void _test_preadv2() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    const char wbuf[] = "0123456789";
    int fd, rv;
    _set_contents(&adf, wbuf, sizeof(wbuf));

    // the total buffer size should not be larger than the number of bytes available to read
    char buf_1[4] = {0};
    char buf_2[3] = {0};
    g_assert_cmpint(sizeof(wbuf), >=, sizeof(buf_1) + sizeof(buf_2));

    struct iovec iov[3] = {0};
    iov[0].iov_base = buf_1;
    iov[0].iov_len = sizeof(buf_1);
    iov[2].iov_base = buf_2;
    iov[2].iov_len = sizeof(buf_2);

    assert_nonneg_errno(fd = open(adf.name, O_RDONLY));

    assert_nonneg_errno(rv = preadv2(fd, iov, sizeof(iov) / sizeof(*iov), 0, 0));
    g_assert_cmpint(rv, ==, iov[0].iov_len + iov[2].iov_len);
    g_assert_cmpmem(iov[0].iov_base, iov[0].iov_len, wbuf, iov[0].iov_len);
    g_assert_cmpmem(iov[2].iov_base, iov[2].iov_len, wbuf + iov[0].iov_len, iov[2].iov_len);

    // should still be at position 0
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, 0);

    // only read 5 bytes from now on
    iov[0].iov_len = 2;
    iov[2].iov_len = 3;

    // pread from non-zero offset
    memset(buf_1, 0, sizeof(buf_1));
    memset(buf_2, 0, sizeof(buf_2));
    assert_nonneg_errno(rv = preadv2(fd, iov, sizeof(iov) / sizeof(*iov), 2, 0));
    g_assert_cmpint(rv, ==, iov[0].iov_len + iov[2].iov_len);
    g_assert_cmpmem(iov[0].iov_base, iov[0].iov_len, "23", 2);
    g_assert_cmpmem(iov[2].iov_base, iov[2].iov_len, "456", 3);

    // should still be at position 0
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, 0);

    // seek to end
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_END));
    g_assert_cmpint(rv, ==, sizeof(wbuf));

    // reading earlier offset should work the same
    memset(buf_1, 0, sizeof(buf_1));
    memset(buf_2, 0, sizeof(buf_2));
    assert_nonneg_errno(rv = preadv2(fd, iov, sizeof(iov) / sizeof(*iov), 4, 0));
    g_assert_cmpint(rv, ==, iov[0].iov_len + iov[2].iov_len);
    g_assert_cmpmem(iov[0].iov_base, iov[0].iov_len, "45", 2);
    g_assert_cmpmem(iov[2].iov_base, iov[2].iov_len, "678", 3);

    // should still be at EOF
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, sizeof(wbuf));

    // seek to middle
    assert_nonneg_errno(rv = lseek(fd, 3, SEEK_SET));
    g_assert_cmpint(rv, ==, 3);

    // reading from an offset of -1 should disable the offset argument
    memset(buf_1, 0, sizeof(buf_1));
    memset(buf_2, 0, sizeof(buf_2));
    assert_nonneg_errno(rv = preadv2(fd, iov, sizeof(iov) / sizeof(*iov), -1, 0));
    g_assert_cmpint(rv, ==, iov[0].iov_len + iov[2].iov_len);
    g_assert_cmpmem(iov[0].iov_base, iov[0].iov_len, "34", 2);
    g_assert_cmpmem(iov[2].iov_base, iov[2].iov_len, "567", 3);

    // offset should have been updated
    assert_nonneg_errno(rv = lseek(fd, 0, SEEK_CUR));
    g_assert_cmpint(rv, ==, 8);

    // seek to middle
    assert_nonneg_errno(rv = lseek(fd, 3, SEEK_SET));
    g_assert_cmpint(rv, ==, 3);

    // reading from an offset of -2 should result in an error
    memset(buf_1, 0, sizeof(buf_1));
    memset(buf_2, 0, sizeof(buf_2));
    rv = preadv2(fd, iov, sizeof(iov) / sizeof(*iov), -2, 0);
    g_assert_cmpint(rv, ==, -1);
    assert_errno_is(EINVAL);

    assert_nonneg_errno(close(fd));
}

static void _test_lseek() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    const char wbuf[] = "test file lseek";
    char rbuf[sizeof(wbuf)] = {0};
    int fd, rv;
    assert_nonneg_errno(fd = open(adf.name, O_RDWR));
    assert_nonneg_errno(rv = write(fd, wbuf, sizeof(wbuf)));
    g_assert_cmpint(rv, ==, sizeof(wbuf));
    assert_nonneg_errno(lseek(fd, 0, SEEK_SET));
    assert_nonneg_errno(rv = read(fd, rbuf, sizeof(wbuf)));
    g_assert_cmpint(rv, ==, sizeof(wbuf));
    g_assert_cmpstr(rbuf, ==, wbuf);
    assert_nonneg_errno(close(fd));
}

static void _test_fopen() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    FILE* file;
    assert_nonnull_errno(file = fopen(adf.name, "r"));
    fclose(file); // not testing fclose yet so don't assert here
}

static void _test_fclose() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    FILE* file;
    assert_nonnull_errno(file = fopen(adf.name, "r"));
    assert_nonneg_errno(fclose(file));
}

static void _test_fileno() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    FILE* file;
    assert_nonnull_errno(file = fopen(adf.name, "r"));
    assert_nonneg_errno(fileno(file));
    assert_nonneg_errno(fclose(file));
}

static void _test_fwrite() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    const char wbuf[] = "test file fwrite";
    FILE* file;
    size_t rv;
    assert_nonnull_errno(file = fopen(adf.name, "r+"));
    assert_nonneg_errno(rv = fwrite(wbuf, sizeof(char), sizeof(wbuf) / sizeof(char), file));
    g_assert_cmpint(rv, ==, sizeof(wbuf));
    assert_nonneg_errno(fclose(file));
}

static void _test_fread() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    const char wbuf[] = "test file fread";
    char rbuf[sizeof(wbuf)] = {0};
    FILE* file;
    size_t rv;
    _set_contents(&adf, wbuf, sizeof(wbuf));
    assert_nonnull_errno(file = fopen(adf.name, "r"));
    assert_nonneg_errno(rv = fread(rbuf, sizeof(char), sizeof(wbuf), file));
    g_assert_cmpint(rv, ==, sizeof(wbuf));
    g_assert_cmpstr(rbuf, ==, wbuf);
    assert_nonneg_errno(fclose(file));
}

static void _test_fprintf() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    const char wbuf[] = "test file fprintf";
    FILE* file;
    int rv;
    assert_nonnull_errno(file = fopen(adf.name, "r+"));
    assert_nonneg_errno(rv = fprintf(file, "%s", wbuf));
    g_assert_cmpint(rv, ==, sizeof(wbuf) - 1); // null byte not included in count
    assert_nonneg_errno(fclose(file));
}

static void _test_fscanf() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    const char wbuf[] = "testfilefscanf";
    char rbuf[sizeof(wbuf)] = {0};
    FILE* file;
    _set_contents(&adf, wbuf, sizeof(wbuf));
    assert_nonnull_errno(file = fopen(adf.name, "r"));
    assert_true_errno(fscanf(file, "%s", rbuf) != EOF);
    g_assert_cmpstr(rbuf, ==, "testfilefscanf"); // fails with wbuf, not sure why
    assert_nonneg_errno(fclose(file));
}

static void _test_fchmod() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    FILE* file;
    int fd;
    assert_nonnull_errno(file = fopen(adf.name, "r+"));
    assert_nonneg_errno(fd = fileno(file));
    /* set permissions to owner user/group only */
    assert_nonneg_errno(fchmod(fd, S_IRUSR | S_IWUSR | S_IRGRP | S_IWGRP));
    assert_nonneg_errno(fclose(file));
}

static void _test_stat() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();

    assert_nonneg_errno(chmod(adf.name, S_IRUSR | S_IWUSR | S_IRGRP | S_IWGRP));

    struct stat filestat = {0};
    assert_nonneg_errno(stat(adf.name, &filestat));

    g_assert_cmpint(filestat.st_mode & S_IXOTH, ==, 0);
    g_assert_cmpint(filestat.st_mode & S_IWOTH, ==, 0);
    g_assert_cmpint(filestat.st_mode & S_IROTH, ==, 0);
    g_assert_cmpint(filestat.st_nlink, ==, 1);
    g_assert_cmpint(filestat.st_size, ==, 0);

    // Test an empty path.
    g_assert_cmpint(stat("", &filestat), ==, -1);
    assert_errno_is(ENOENT);

    /* success! */
}

static void _test_fstat() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    FILE* file;
    int fd;

    assert_nonnull_errno(file = fopen(adf.name, "r+"));

    assert_nonneg_errno(fd = fileno(file));
    assert_nonneg_errno(fchmod(fd, S_IRUSR | S_IWUSR | S_IRGRP | S_IWGRP));

    struct stat filestat = {0};
    assert_nonneg_errno(fstat(fd, &filestat));

    g_assert_cmpint(filestat.st_mode & S_IXOTH, ==, 0);
    g_assert_cmpint(filestat.st_mode & S_IWOTH, ==, 0);
    g_assert_cmpint(filestat.st_mode & S_IROTH, ==, 0);
    g_assert_cmpint(filestat.st_nlink, ==, 1);
    g_assert_cmpint(filestat.st_size, ==, 0);

    /* success! */
    fclose(file);
}

static void _test_fstatat() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();

    assert_nonneg_errno(chmod(adf.name, S_IRUSR | S_IWUSR | S_IRGRP | S_IWGRP));

    DIR* dir;
    assert_nonnull_errno(dir = opendir(dirname(adf.name)));

    int this_dirfd;
    assert_nonneg_errno(this_dirfd = dirfd(dir));

    struct stat filestat = {0};
    assert_nonneg_errno(fstatat(this_dirfd, basename(adf.name), &filestat, 0));

    g_assert_cmpint(filestat.st_mode & S_IXOTH, ==, 0);
    g_assert_cmpint(filestat.st_mode & S_IWOTH, ==, 0);
    g_assert_cmpint(filestat.st_mode & S_IROTH, ==, 0);
    g_assert_cmpint(filestat.st_nlink, ==, 1);
    g_assert_cmpint(filestat.st_size, ==, 0);

    memset(&filestat, 0, sizeof(filestat));

    assert_nonneg_errno(fstatat(AT_FDCWD, adf.name, &filestat, 0));

    g_assert_cmpint(filestat.st_mode & S_IXOTH, ==, 0);
    g_assert_cmpint(filestat.st_mode & S_IWOTH, ==, 0);
    g_assert_cmpint(filestat.st_mode & S_IROTH, ==, 0);
    g_assert_cmpint(filestat.st_nlink, ==, 1);
    g_assert_cmpint(filestat.st_size, ==, 0);

    /* success! */
    closedir(dir);
}

int faccessat_syscall(int dirfd, const char* pathname, int mode, int flags) {
    // Emulate libc functionality of interpreting flags here... but we don't
    // actually test their functionality. Just validate that they're valid.
    if (flags & ~(AT_EACCESS | AT_SYMLINK_NOFOLLOW)) {
        errno = EINVAL;
        return -1;
    }

    // syscall, intentionally providing junk for the flags parameter, which
    // should be ignored. (Regression for a previous unfiled bug that we had
    // implemented the faccessat *syscall* with the *faccessat *libc* interface).
    return syscall(SYS_faccessat, dirfd, pathname, mode, 0xffffffff);
}

int faccessat2_syscall(int dirfd, const char* pathname, int mode, int flags) {
    return syscall(SYS_faccessat2, dirfd, pathname, mode, flags);
}

static void _test_faccessat_helper(int (*faccessat_fn)(int, const char*, int, int)) {
    // faccessat2 was added in Linux 5.8, which is newer than the oldest kernel
    // we currently support.
    if (!running_in_shadow() && faccessat_fn == faccessat2_syscall) {
        syscall(SYS_faccessat2, 0, 0, 0, 0, 0, 0);
        if (errno == ENOSYS) {
            g_test_skip("kernel doesn't support faccessat2 syscall");
            return;
        }
    }
    g_auto(AutoDeleteFile) adf = _create_auto_file();

    assert_nonneg_errno(chmod(adf.name, S_IRUSR | S_IWUSR | S_IRGRP | S_IWGRP));

    DIR* dir;
    assert_nonnull_errno(dir = opendir(dirname(adf.name)));

    int this_dirfd;
    assert_nonneg_errno(this_dirfd = dirfd(dir));

    // Check permissions we expect to have.
    assert_nonneg_errno(faccessat_fn(this_dirfd, basename(adf.name), F_OK, 0));
    assert_nonneg_errno(faccessat_fn(this_dirfd, basename(adf.name), R_OK, 0));
    assert_nonneg_errno(faccessat_fn(this_dirfd, basename(adf.name), W_OK, 0));
    assert_nonneg_errno(faccessat_fn(this_dirfd, basename(adf.name), F_OK | R_OK | W_OK, 0));

    // These flags are no-ops effectively no-ops in this case.
    // Just validate that they are accepted.
    // TODO: actually test these functionalities.
    assert_nonneg_errno(faccessat_fn(this_dirfd, basename(adf.name), F_OK, 0));
    assert_nonneg_errno(faccessat_fn(this_dirfd, basename(adf.name), F_OK, AT_EACCESS));
    assert_nonneg_errno(faccessat_fn(this_dirfd, basename(adf.name), F_OK, AT_SYMLINK_NOFOLLOW));
    assert_nonneg_errno(
        faccessat_fn(this_dirfd, basename(adf.name), F_OK, AT_EACCESS | AT_SYMLINK_NOFOLLOW));

    // *Not* executable
    g_assert_cmpint(faccessat_fn(this_dirfd, basename(adf.name), X_OK, 0), ==, -1);
    assert_errno_is(EACCES);

    // Bad flags
    g_assert_cmpint(faccessat_fn(this_dirfd, basename(adf.name), F_OK, 0xffffffff), ==, -1);
    assert_errno_is(EINVAL);

    // Bad mode
    g_assert_cmpint(faccessat_fn(this_dirfd, basename(adf.name), 0xffffffff, 0), ==, -1);
    assert_errno_is(EINVAL);

    // Test an empty path.
    g_assert_cmpint(faccessat_fn(this_dirfd, "", F_OK, 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test an empty path.
    g_assert_cmpint(faccessat_fn(AT_FDCWD, "", F_OK, 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test the directory of the temporary file.
    assert_nonneg_errno(faccessat_fn(this_dirfd, ".", F_OK, 0));

    // Test the current working directory.
    assert_nonneg_errno(faccessat_fn(AT_FDCWD, ".", F_OK, 0));

    // success!
    closedir(dir);
}

// faccessat libc function may use either of faccessat or faccessat2 syscalls.
static void _test_faccessat() { _test_faccessat_helper(faccessat); }

// Test both syscalls directly
static void _test_faccessat_syscall() { _test_faccessat_helper(faccessat_syscall); }
static void _test_faccessat2_syscall() { _test_faccessat_helper(faccessat2_syscall); }

int futimesat_syscall(int dirfd, const char* pathname, const struct timeval times[2]) {
    return syscall(SYS_futimesat, dirfd, pathname, times);
}

// Some syscalls are documented as returning ENOENT for an empty path, but most
// don't document the behaviour when the path is empty. Ideally we would have
// tests for all of these syscalls where we could check this, but we don't have
// these tests, so this test checks a handful that we don't test elsewhere.
static void _test_empty_paths() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();

    assert_nonneg_errno(chmod(adf.name, S_IRUSR | S_IWUSR | S_IRGRP | S_IWGRP));

    DIR* dir;
    assert_nonnull_errno(dir = opendir(dirname(adf.name)));

    int this_dirfd;
    assert_nonneg_errno(this_dirfd = dirfd(dir));

    ////////// fstatat //////////

    struct stat filestat = {0};

    // Test an empty path.
    memset(&filestat, 0, sizeof(filestat));
    g_assert_cmpint(fstatat(this_dirfd, "", &filestat, 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test an empty path.
    memset(&filestat, 0, sizeof(filestat));
    g_assert_cmpint(fstatat(AT_FDCWD, "", &filestat, 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test the directory of the temporary file.
    memset(&filestat, 0, sizeof(filestat));
    assert_nonneg_errno(fstatat(this_dirfd, ".", &filestat, 0));

    // Test the current working directory.
    memset(&filestat, 0, sizeof(filestat));
    assert_nonneg_errno(fstatat(AT_FDCWD, ".", &filestat, 0));

    ////////// fchownat //////////

    // Test an empty path.
    g_assert_cmpint(fchownat(this_dirfd, "", -1, -1, 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test an empty path.
    g_assert_cmpint(fchownat(AT_FDCWD, "", -1, -1, 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test the directory of the temporary file.
    assert_nonneg_errno(fchownat(this_dirfd, ".", -1, -1, 0));

    // Test the current working directory.
    assert_nonneg_errno(fchownat(AT_FDCWD, ".", -1, -1, 0));

    ////////// fchmodat //////////

    // Test an empty path.
    g_assert_cmpint(fchmodat(this_dirfd, "", S_IRUSR | S_IWUSR | S_IXUSR, 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test an empty path.
    g_assert_cmpint(fchmodat(AT_FDCWD, "", S_IRUSR | S_IWUSR | S_IXUSR, 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test the directory of the temporary file.
    assert_nonneg_errno(fchmodat(this_dirfd, ".", S_IRUSR | S_IWUSR | S_IXUSR, 0));

    // Test the current working directory.
    assert_nonneg_errno(fchmodat(AT_FDCWD, ".", S_IRUSR | S_IWUSR | S_IXUSR, 0));

    ////////// futimesat //////////

    const struct timeval times_timeval[2] = {0};

    // Test an empty path.
    g_assert_cmpint(futimesat_syscall(this_dirfd, "", times_timeval), ==, -1);
    assert_errno_is(ENOENT);

    // Test an empty path.
    g_assert_cmpint(futimesat_syscall(AT_FDCWD, "", times_timeval), ==, -1);
    assert_errno_is(ENOENT);

    // Test the directory of the temporary file.
    assert_nonneg_errno(futimesat_syscall(this_dirfd, ".", times_timeval));

    // Test the current working directory.
    assert_nonneg_errno(futimesat_syscall(AT_FDCWD, ".", times_timeval));

    ////////// utimensat //////////

    const struct timespec times_timespec[2] = {0};

    // Test an empty path.
    g_assert_cmpint(utimensat(this_dirfd, "", times_timespec, 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test an empty path.
    g_assert_cmpint(utimensat(AT_FDCWD, "", times_timespec, 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test the directory of the temporary file.
    assert_nonneg_errno(utimensat(this_dirfd, ".", times_timespec, 0));

    // The utimensat *syscall* (NOT the libc wrapper), supports a NULL pathname.
    // See utimensat(2).
    assert_nonneg_errno(syscall(SYS_utimensat, this_dirfd, NULL, times_timespec, 0));

    // Behavior of path=NULL + AT_FDCWD is undocumented, but experimentally returns EFAULT.
    g_assert_cmpint(syscall(SYS_utimensat, AT_FDCWD, NULL, times_timespec, 0), ==, -1);
    assert_errno_is(EFAULT);

    // Test the current working directory.
    assert_nonneg_errno(utimensat(AT_FDCWD, ".", times_timespec, 0));

    ////////// faccessat //////////

    // we test this separately in '_test_faccessat_helper'

    ////////// mkdirat //////////

    // Test an empty path.
    g_assert_cmpint(mkdirat(this_dirfd, "", S_IRWXU), ==, -1);
    assert_errno_is(ENOENT);

    // Test an empty path.
    g_assert_cmpint(mkdirat(AT_FDCWD, "", S_IRWXU), ==, -1);
    assert_errno_is(ENOENT);

    // Test the directory of the temporary file.
    g_assert_cmpint(mkdirat(this_dirfd, ".", S_IRWXU), ==, -1);
    assert_errno_is(EEXIST);

    // Test the current working directory.
    g_assert_cmpint(mkdirat(AT_FDCWD, ".", S_IRWXU), ==, -1);
    assert_errno_is(EEXIST);

    ////////// mknodat //////////

    // Test an empty path.
    g_assert_cmpint(mknodat(this_dirfd, "", S_IRWXU | S_IFREG, 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test an empty path.
    g_assert_cmpint(mknodat(AT_FDCWD, "", S_IRWXU | S_IFREG, 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test the directory of the temporary file.
    g_assert_cmpint(mknodat(this_dirfd, ".", S_IRWXU | S_IFREG, 0), ==, -1);
    assert_errno_is(EEXIST);

    // Test the current working directory.
    g_assert_cmpint(mknodat(AT_FDCWD, ".", S_IRWXU | S_IFREG, 0), ==, -1);
    assert_errno_is(EEXIST);

    ////////// unlinkat //////////

    // Test an empty path.
    g_assert_cmpint(unlinkat(this_dirfd, "", 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test an empty path.
    g_assert_cmpint(unlinkat(AT_FDCWD, "", 0), ==, -1);
    assert_errno_is(ENOENT);

    // Test the directory of the temporary file.
    g_assert_cmpint(unlinkat(this_dirfd, ".", 0), ==, -1);
    assert_errno_is(EISDIR);

    // Test the current working directory.
    g_assert_cmpint(unlinkat(AT_FDCWD, ".", 0), ==, -1);
    assert_errno_is(EISDIR);

    ////////// symlinkat //////////

    // Test an empty path.
    g_assert_cmpint(symlinkat("foo", this_dirfd, ""), ==, -1);
    assert_errno_is(ENOENT);

    // Test an empty path.
    g_assert_cmpint(symlinkat("foo", AT_FDCWD, ""), ==, -1);
    assert_errno_is(ENOENT);

    // Test the directory of the temporary file.
    g_assert_cmpint(symlinkat("foo", this_dirfd, "."), ==, -1);
    assert_errno_is(EEXIST);

    // Test the current working directory.
    g_assert_cmpint(symlinkat("foo", AT_FDCWD, "."), ==, -1);
    assert_errno_is(EEXIST);

    ////////// readlinkat //////////

    char buf[50] = {0};

    // Test an empty path.
    g_assert_cmpint(readlinkat(this_dirfd, "", buf, sizeof(buf)), ==, -1);
    assert_errno_is(ENOENT);

    // Test an empty path.
    g_assert_cmpint(readlinkat(AT_FDCWD, "", buf, sizeof(buf)), ==, -1);
    assert_errno_is(ENOENT);

    // Test the directory of the temporary file.
    g_assert_cmpint(readlinkat(this_dirfd, ".", buf, sizeof(buf)), ==, -1);
    assert_errno_is(EINVAL);

    // Test the current working directory.
    g_assert_cmpint(readlinkat(AT_FDCWD, ".", buf, sizeof(buf)), ==, -1);
    assert_errno_is(EINVAL);

    ////////// statx //////////

    struct statx statxbuf = {0};

    // Test an empty path.
    g_assert_cmpint(statx(this_dirfd, "", 0, 0, &statxbuf), ==, -1);
    assert_errno_is(ENOENT);

    // Test an empty path.
    g_assert_cmpint(statx(AT_FDCWD, "", 0, 0, &statxbuf), ==, -1);
    assert_errno_is(ENOENT);

    // Test the directory of the temporary file.
    assert_nonneg_errno(statx(this_dirfd, ".", 0, 0, &statxbuf));

    // Test the current working directory.
    assert_nonneg_errno(statx(AT_FDCWD, ".", 0, 0, &statxbuf));

    //////////

    // success!
    closedir(dir);
}

static void _test_dir() {
    g_auto(AutoDeleteFile) adf = _create_auto_dir();
    DIR* dir;
    int dirfd;
    struct dirent* de;

    // Make the new directory and make sure we can open it.
    assert_nonneg_errno(dirfd = open(adf.name, O_RDONLY));
    assert_nonneg_errno(close(dirfd));

    // Make sure we can get the contents.
    assert_nonnull_errno(dir = opendir(adf.name));
    assert_nonnull_errno(de = readdir(dir));
    while (de) {
        g_assert_nonnull(de->d_name);
        // Get the next, now it's OK if NULL.
        de = readdir(dir);
    }

    // Close and remove the directory.
    assert_nonneg_errno(closedir(dir));
    assert_nonneg_errno(rmdir(adf.name));
}

static void _test_tmpfile() {
    const char wbuf[] = "test file tmpfile";
    char rbuf[sizeof(wbuf)] = {0};
    FILE* file;
    int fd;
    size_t rv;

    // Create temporary file and test i/o
    assert_nonnull_errno(file = tmpfile());
    assert_nonneg_errno(fd = fileno(file));
    assert_nonneg_errno(rv = fwrite(wbuf, sizeof(char), sizeof(wbuf) / sizeof(char), file));
    g_assert_cmpint(rv, ==, sizeof(wbuf));
    rewind(file);
    assert_nonneg_errno(rv = fread(rbuf, sizeof(char), sizeof(wbuf), file));
    g_assert_cmpint(rv, ==, sizeof(wbuf));
    g_assert_cmpstr(rbuf, ==, wbuf);

    assert_nonneg_errno(fclose(file));
}

static void _test_dup() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    char rbuf[3] = {0};
    int fd, fd2;
    ssize_t rv;

    // write "aa" on original fd
    assert_nonneg_errno(fd = open(adf.name, O_RDWR));
    assert_nonneg_errno(rv = write(fd, "aa", 3));
    g_assert_cmpint(rv, ==, 3);

    // dup and write "bb" on new fd
    assert_nonneg_errno(fd2 = dup(fd));
    assert_nonneg_errno(rv = write(fd2, "bb", 3));
    g_assert_cmpint(rv, ==, 3);

    // reset the file offset for the original fd
    lseek(fd, 0, SEEK_SET);

    // read "aa" on new fd
    assert_nonneg_errno(rv = read(fd2, rbuf, sizeof(rbuf)));
    g_assert_cmpint(rv, ==, sizeof(rbuf));
    g_assert_cmpstr(rbuf, ==, "aa");

    // read "bb" on original fd
    assert_nonneg_errno(rv = read(fd, rbuf, sizeof(rbuf)));
    g_assert_cmpint(rv, ==, sizeof(rbuf));
    g_assert_cmpstr(rbuf, ==, "bb");

    assert_nonneg_errno(close(fd));
    assert_nonneg_errno(close(fd2));
}

// The kernel defines TCGETS2 etc. using `sizeof(struct termios2)`, but that struct comes from
// <asm/termbits.h>, which conflicts with <termios.h>. `struct termios2` is 44 bytes on x86-64.
#define TEST_TCGETS2 _IOR('T', 0x2A, char[44])
#define TEST_TCSETS2 _IOW('T', 0x2B, char[44])
#define TEST_TCSETSW2 _IOW('T', 0x2C, char[44])
#define TEST_TCSETSF2 _IOW('T', 0x2D, char[44])

static void _ioctl_check_enotty(int fd, unsigned long request) {
    struct termios term = {0};
    int rv = ioctl(fd, request, &term);
    g_assert_cmpint(rv, ==, -1);
    assert_errno_is(ENOTTY);
}

static void _test_ioctl_tty() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();
    int fd;

    assert_nonneg_errno(fd = open(adf.name, O_RDWR));

    // see 'man tty_ioctl' and 'man termios'
    _ioctl_check_enotty(fd, TCGETS);
    _ioctl_check_enotty(fd, TCSETS);
    _ioctl_check_enotty(fd, TCSETSW);
    _ioctl_check_enotty(fd, TCSETSF);
    _ioctl_check_enotty(fd, TCGETA);
    _ioctl_check_enotty(fd, TCSETA);
    _ioctl_check_enotty(fd, TCSETAW);
    _ioctl_check_enotty(fd, TCSETAF);
    _ioctl_check_enotty(fd, TIOCGWINSZ);
    _ioctl_check_enotty(fd, TIOCSWINSZ);
    // glibc 2.42+ uses these in tcgetattr() and tcsetattr()
    _ioctl_check_enotty(fd, TEST_TCGETS2);
    _ioctl_check_enotty(fd, TEST_TCSETS2);
    _ioctl_check_enotty(fd, TEST_TCSETSW2);
    _ioctl_check_enotty(fd, TEST_TCSETSF2);

    // in glibc, isatty() calls tcgetattr() which makes the ioctl call
    int rv = isatty(fd);
    g_assert_cmpint(rv, ==, 0);
    assert_errno_is(ENOTTY);
}

__attribute__((unused)) static void _test_iov() {
    g_auto(AutoDeleteFile) adf = _create_auto_file();

    FILE* file;
    assert_nonnull_errno(file = fopen(adf.name, "w+"));

    int filed;
    assert_nonneg_errno(filed = fileno(file));

    struct iovec iov[UIO_MAXIOV];

    int rv = 0;
    int expected_errno = 0;
    int expected_rv = 0;

// Prevent warning (which would get elevated to error) for passing out-of-range
// sizes  in 3rd parameter to readv.
#pragma GCC diagnostic push
#if defined(__GNUC__) && __GNUC__ >= 11
// Range checks that fail below for the 3rd parameter to `readv`.
#pragma GCC diagnostic ignored "-Wstringop-overflow="
#pragma GCC diagnostic ignored "-Wstringop-overread"
#endif
    g_assert_cmpint(readv(filed, iov, -1), ==, -1);
    assert_errno_is(EINVAL);

    g_assert_cmpint(readv(filed, iov, UIO_MAXIOV+1), ==, -1);
    assert_errno_is(EINVAL);
#pragma GCC diagnostic pop

    // Invalid fd
    g_assert_cmpint(readv(1923, iov, UIO_MAXIOV), ==, -1);
    assert_errno_is(EBADF);

    // '0' iovcnt
    assert_nonneg_errno(readv(filed, iov, 0));

#define ARRAY_LENGTH(arr)  (sizeof (arr) / sizeof ((arr)[0]))

    // make all bases point to a string but all len to 0
    for (int i = 0; i < ARRAY_LENGTH(iov); ++i) {
        iov[i].iov_base = "REAL DATA";
        iov[i].iov_len = 0;
    }

    // should write 0 bytes
    g_assert_cmpint(writev(filed, iov, ARRAY_LENGTH(iov)), ==, 0);

    // make all bases share the same buf
    for (int i = 0; i < ARRAY_LENGTH(iov); ++i) {
        iov[i].iov_base = NULL;
        iov[i].iov_len = 80;
    }

    // should read 0 bytes
    g_assert_cmpint(readv(filed, iov, ARRAY_LENGTH(iov)), ==, 0);

    // write two real blocks
    for (int i = 0; i < ARRAY_LENGTH(iov); ++i) {
        iov[i].iov_base = "REAL DATA";
        iov[i].iov_len = 0;
    }

    const char block_1_data[] = "hellloo o 12  o .<  oadsa flasll llallal";
    iov[31].iov_base = (void*)block_1_data;
    iov[31].iov_len = strlen(block_1_data);

    const char block_2_data[] = "___ = ==xll3kjf l  llxkf 0487oqlkj kjalskkkf";
    iov[972].iov_base = (void*)block_2_data;
    iov[972].iov_len = strlen(block_2_data);

    g_assert_cmpint(writev(filed, iov, ARRAY_LENGTH(iov)), ==,
                    strlen(block_1_data) + strlen(block_2_data));

    // read it back in

    // shadow doesn't implement seek, so we have to close the file
    // and reopen it
    fclose(file);
    file = fopen(adf.name, "r");
    filed = fileno(file);

    char sharedreadbuf[14] = {[0 ... 13] = 'y'};
    const char compare_buf[14] = {[0 ... 13] = 'y'};
    for (int i = 0; i < ARRAY_LENGTH(iov); ++i) {
        iov[i].iov_base = sharedreadbuf;
        iov[i].iov_len = 0;
    }

    // should read 0 bytes
    g_assert_cmpint(readv(filed, iov, ARRAY_LENGTH(iov)), ==, 0);

    // make sure our shared buf have not been touched
    for (int i = 0; i < ARRAY_LENGTH(iov); ++i) {
        g_assert_cmpint(iov[i].iov_len, ==, 0);
    }
    g_assert_cmpmem(sharedreadbuf, sizeof(compare_buf), compare_buf,
                    sizeof(compare_buf));

    /****
     **** read into one base
     ****/

    // to contain data read by readv(). "- 1" to discount the
    // nul-terminator
    const size_t num_real_bytes = (sizeof(block_1_data) - 1) + (sizeof(block_2_data) - 1);
    size_t readbuf_size = num_real_bytes + 5;
    void* readbuf = calloc(1, readbuf_size);
    for(int j = 0; j < (readbuf_size); j++) {
        ((char*)readbuf)[j] = 'z';
    }
    iov[1023].iov_base = readbuf;
    iov[1023].iov_len = readbuf_size;

    // verify
    g_assert_cmpint(readv(filed, iov, ARRAY_LENGTH(iov)), ==,
                    strlen(block_1_data) + strlen(block_2_data));

    for (int i = 0; i < ARRAY_LENGTH(iov); ++i) {
        if (i == 1023) {
            // readv should not have touched the iov_len
            g_assert_cmpint(iov[i].iov_len, ==, readbuf_size);
        } else {
            g_assert_cmpint(iov[i].iov_len, ==, 0);
            g_assert_cmpmem(iov[i].iov_base, sizeof(compare_buf), compare_buf,
                            sizeof(compare_buf));
        }
    }

    g_assert_cmpmem(readbuf, strlen(block_1_data), block_1_data,
                    strlen(block_1_data));
    g_assert_cmpmem(readbuf + strlen(block_1_data), strlen(block_2_data),
                    block_2_data, strlen(block_2_data));
    g_assert_cmpmem(readbuf + strlen(block_1_data) + strlen(block_2_data), 5,
                    "zzzzz", 5);

    free(readbuf);
    readbuf = NULL;

    /****
     **** read into two bases
     ****/

    fclose(file);
    file = fopen(adf.name, "r");
    filed = fileno(file);

    for (int i = 0; i < ARRAY_LENGTH(iov); ++i) {
        iov[i].iov_base = NULL;
        iov[i].iov_len = 0;
    }

    char buf1[13];
    char buf2[4];
    iov[441].iov_base = buf1;
    iov[441].iov_len = sizeof buf1;
    iov[442].iov_base = buf2;
    iov[442].iov_len = sizeof buf2;

    g_assert_cmpint(readv(filed, iov, ARRAY_LENGTH(iov)), ==,
                    (sizeof buf1) + (sizeof buf2));

    for (int i = 0; i < ARRAY_LENGTH(iov); ++i) {
        if (i == 441) {
            g_assert_cmpmem(iov[i].iov_base, iov[i].iov_len, "hellloo o 12 ",
                            sizeof buf1);
        } else if (i == 442) {
            g_assert_cmpmem(iov[i].iov_base, iov[i].iov_len, " o .",
                            sizeof buf2);
        } else {
            g_assert_cmpint(iov[i].iov_len, ==, 0);
        }
    }

    /* success */
    fclose(file);
}

int main(int argc, char* argv[]) {
    g_test_init(&argc, &argv, NULL);

    // These are generally ordered by increasing level of required functionality.
    // I.e., later tests use some of the functions tested in earlier tests.
    g_test_add_func("/file/open", _test_open);
    g_test_add_func("/file/open_returns_lowest", _test_open_returns_lowest);
    g_test_add_func("/file/openat", _test_openat);
    g_test_add_func("/file/close", _test_close);
    g_test_add_func("/file/close_nonexistent", _test_close_nonexistent);
    g_test_add_func("/file/write", _test_write);
    g_test_add_func("/file/pwrite", _test_pwrite);
    g_test_add_func("/file/writev", _test_writev);
    g_test_add_func("/file/pwritev", _test_pwritev);
    g_test_add_func("/file/pwritev2", _test_pwritev2);
    g_test_add_func("/file/read", _test_read);
    g_test_add_func("/file/pread", _test_pread);
    g_test_add_func("/file/readv", _test_readv);
    g_test_add_func("/file/preadv", _test_preadv);
    g_test_add_func("/file/preadv2", _test_preadv2);
    g_test_add_func("/file/lseek", _test_lseek);
    g_test_add_func("/file/fopen", _test_fopen);
    g_test_add_func("/file/fclose", _test_fclose);
    g_test_add_func("/file/fileno", _test_fileno);
    g_test_add_func("/file/fwrite", _test_fwrite);
    g_test_add_func("/file/fread", _test_fread);
    g_test_add_func("/file/fprintf", _test_fprintf);
    g_test_add_func("/file/fscanf", _test_fscanf);
    g_test_add_func("/file/chmod", _test_fchmod);
    g_test_add_func("/file/fstat", _test_fstat);
    g_test_add_func("/file/fstatat", _test_fstatat);
    g_test_add_func("/file/faccessat", _test_faccessat);
    g_test_add_func("/file/faccessat_syscall", _test_faccessat_syscall);
    g_test_add_func("/file/faccessat2_syscall", _test_faccessat2_syscall);
    g_test_add_func("/file/test_empty_paths", _test_empty_paths);
    g_test_add_func("/file/stat", _test_stat);

    g_test_add_func("/file/dir", _test_dir);
    g_test_add_func("/file/tmpfile", _test_tmpfile);
    g_test_add_func("/file/dup", _test_dup);
    g_test_add_func("/file/ioctl_tty", _test_ioctl_tty);

    //    TODO: debug and fix iov test
    //    g_test_add_func("/file/iov", _test_iov);

    return g_test_run();
}
