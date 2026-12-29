A list of changes since the latest Shadow release.

Changes since v3.3.0:

Documentation / policy updates:

* Ended support for Debian 11 (the LTS support ended 31 Aug 2026: https://endoflife.date/debian)

MAJOR changes (breaking):

*

MINOR changes (backwards-compatible):

* Support the `mlock` and `munlock` syscalls by running them natively. The .NET runtime
  needs `mlock` to start when `membarrier` isn't available.
* Added a "long" option for the `experimental.strace_logging_mode` configuration option.
* The experimental command-line option `--use-memory-manager` (experimental
  config option `use_memory_manager`) has been removed. This was a complex
  optimization that mapped managed process memory into memory shared with shadow
  so that it could access it directly. At the time that it was introduced, this
  was a huge improvement over copying a word at a time through `ptrace`
  operations. Since then, we've migrated the "copying" path to use the much more
  efficient `process_vm_readv` and `process_vm_writev` syscalls instead of
  `ptrace`, which made it nearly as fast as the "mapped" path.  Meanwhile, the
  "mapped" path has been expensive to maintain and prone to subtle bugs, and has
  never updated to be compatible with emulating the `exec` syscall. (#3780)
* Add new quic-based performance testing code and test cases. These only build
  when using `./setup build --perf`, and then can be tested with
  `./setup test qperf`. Added a new CI job to build and run the qperf tests in
  a separate CI container.
* Redesign the router subsystem Shadow uses to move packets between network
  interfaces and through the simulated network. The new design supports setting
  separate rate limits for network interface devices, and introduces a global
  CoDel queue on the upstream side (in addition to the downstream side).
* Add new option `experimental.use_new_router` for configuring Shadow to use a
  codel queue in both the upstream and the downstream directions while modeling
  network bandwidth rate limits for each host. If not set, the default mimics
  the prior behavior, which only applied codel to downstream packets.
* Writes that fail with `EPIPE` on pipes, unix stream sockets, and TCP sockets
  now raise `SIGPIPE`, unless `MSG_NOSIGNAL` is set. (#2075)
* Add new option `experimental.pcap_use_nanos` for writing pcap files with
  nanosecond timestamps. This will become the default in a future version and the
  option will be removed. (#3185)

PATCH changes (bugfixes):

* Avoid lowering native resource limits of managed processes beyond what is needed
for shadow's `LD_PRELOAD`d shim to function. (#3682 fixing #3681)
* Fixed a bug where setting `hosts.<hostname>.bandwidth_up` was ineffective. (#3699)
* Fixed a bug where if `hosts.<hostname>.bandwidth_down` was configured for a host,
  it would also overwrite the host's `bandwidth_up`. (#3699)
* Fixed a bug that sometimes prevented TCP connections from shutting down properly. (#3814)
* Fixed `isatty()` and other `termios` functions setting `errno` to `EINVAL` instead of `ENOTTY`
  with glibc 2.42 and newer, which use the `TCGETS2` family of ioctls. (fixing #3841)

Full changelog since v3.3.0:

- [Merged PRs v3.3.0..HEAD](https://github.com/shadow/shadow/pulls?q=is%3Apr%20merged%3A2025-10-16T11%3A30-0400..2033-12-30T20%3A30-0400)
- [Closed issues v3.3.0..HEAD](https://github.com/shadow/shadow/issues?q=is%3Aissue%20closed%3A2025-10-16T11%3A30-0400..2033-12-30T20%3A30-0400)
- [Full compare v3.3.0..HEAD](https://github.com/shadow/shadow/compare/v3.3.0...HEAD)
