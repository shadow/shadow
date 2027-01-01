/*
 * The Shadow Simulator
 * See LICENSE for licensing information
 */

#include "main/host/syscall/handler/unistd.h"

#include <errno.h>
#include <stdio.h>
#include <sys/utsname.h>

#include "lib/logger/logger.h"
#include "main/bindings/c/bindings.h"
#include "main/core/worker.h"
#include "main/host/descriptor/descriptor.h"
#include "main/host/descriptor/regular_file.h"
#include "main/host/process.h"
#include "main/host/syscall/protected.h"

///////////////////////////////////////////////////////////
// Helpers
///////////////////////////////////////////////////////////

SyscallReturn _syscallhandler_readHelper(SyscallHandler* sys, int fd, UntypedForeignPtr bufPtr,
                                         size_t reqBufSize, off_t offset, bool doPread) {
    trace("trying to read %zu bytes on fd %i at offset %li", reqBufSize, fd, offset);

    /* Get the descriptor. */
    LegacyFile* desc = thread_getRegisteredLegacyFile(rustsyscallhandler_getThread(sys), fd);
    if (!desc) {
        return syscallreturn_makeDoneErrno(EBADF);
    }

    /* Some logic depends on the descriptor type. */
    LegacyFileType dType = legacyfile_getType(desc);

    /* We only use this legacy handler for legacy regular files. */
    if (dType != DT_FILE) {
        panic("Should have handled this in the rust syscall handler");
    }

    /* Now it's an error if the descriptor is closed. */
    int errorCode = _syscallhandler_validateLegacyFile(desc, DT_FILE);
    if (errorCode != 0) {
        return syscallreturn_makeDoneErrno(-errorCode);
    }
    utility_debugAssert(desc);

    /* TODO: Dynamically compute size based on how much data is actually
     * available in the descriptor. */
    size_t bufSize = MIN(reqBufSize, SYSCALL_IO_BUFSIZE);
    char* buf = malloc(bufSize);
    utility_alwaysAssert(buf != NULL);

    ssize_t result = 0;

    if (!doPread) {
        utility_debugAssert(offset == 0);
        result = regularfile_read(
            (RegularFile*)desc, rustsyscallhandler_getHost(sys), buf, bufSize);
    } else {
        result = regularfile_pread(
            (RegularFile*)desc, rustsyscallhandler_getHost(sys), buf, bufSize, offset);
    }

    if (result > 0) {
        // Write back `result` bytes of the data.
        int errcode = process_writePtr(rustsyscallhandler_getProcess(sys), bufPtr, buf, result);
        if (errcode < 0) {
            result = errcode;
        }
    }
    free(buf);
    buf = NULL;

    utility_alwaysAssert(result != -EWOULDBLOCK);

    return syscallreturn_makeDoneI64(result);
}

SyscallReturn _syscallhandler_writeHelper(SyscallHandler* sys, int fd, UntypedForeignPtr bufPtr,
                                          size_t reqBufSize, off_t offset, bool doPwrite) {
    trace("trying to write %zu bytes on fd %i at offset %li", reqBufSize, fd, offset);

    /* Get the descriptor. */
    LegacyFile* desc = thread_getRegisteredLegacyFile(rustsyscallhandler_getThread(sys), fd);
    if (!desc) {
        return syscallreturn_makeDoneErrno(EBADF);
    }

    /* Some logic depends on the descriptor type. */
    LegacyFileType dType = legacyfile_getType(desc);

    /* We only use this legacy handler for legacy regular files. */
    if (dType != DT_FILE) {
        panic("Should have handled this in the rust syscall handler");
    }

    /* Now it's an error if the descriptor is closed. */
    gint errorCode = _syscallhandler_validateLegacyFile(desc, DT_FILE);
    if (errorCode != 0) {
        return syscallreturn_makeDoneErrno(-errorCode);
    }
    utility_debugAssert(desc);

    /* TODO: Dynamically compute size based on how much data is actually
     * available in the descriptor. */
    size_t bufSize = MIN(reqBufSize, SYSCALL_IO_BUFSIZE);
    char* buf = malloc(bufSize);
    utility_alwaysAssert(buf != NULL);
    errorCode = process_readPtr(rustsyscallhandler_getProcess(sys), buf, bufPtr, bufSize);
    if (errorCode < 0) {
        return syscallreturn_makeDoneErrno(-errorCode);
    }

    ssize_t result = 0;

    if (!doPwrite) {
        utility_debugAssert(offset == 0);
        result = regularfile_write((RegularFile*)desc, buf, bufSize);
    } else {
        result = regularfile_pwrite((RegularFile*)desc, buf, bufSize, offset);
    }

    free(buf);
    buf = NULL;

    utility_alwaysAssert(result != -EWOULDBLOCK);

    return syscallreturn_makeDoneI64(result);
}

///////////////////////////////////////////////////////////
// System Calls
///////////////////////////////////////////////////////////

SyscallReturn syscallhandler_read(SyscallHandler* sys, const SyscallArgs* args) {
    return _syscallhandler_readHelper(
        sys, args->args[0].as_i64, args->args[1].as_ptr, args->args[2].as_u64, 0, false);
}

SyscallReturn syscallhandler_pread64(SyscallHandler* sys, const SyscallArgs* args) {
    return _syscallhandler_readHelper(sys, args->args[0].as_i64, args->args[1].as_ptr,
                                      args->args[2].as_u64, args->args[3].as_i64, true);
}

SyscallReturn syscallhandler_write(SyscallHandler* sys, const SyscallArgs* args) {
    return _syscallhandler_writeHelper(
        sys, args->args[0].as_i64, args->args[1].as_ptr, args->args[2].as_u64, 0, false);
}

SyscallReturn syscallhandler_pwrite64(SyscallHandler* sys, const SyscallArgs* args) {
    return _syscallhandler_writeHelper(sys, args->args[0].as_i64, args->args[1].as_ptr,
                                       args->args[2].as_u64, args->args[3].as_i64, true);
}
