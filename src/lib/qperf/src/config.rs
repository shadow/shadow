use std::io::BufWriter;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use quiche::{Config, Connection};

/// Runs a quic-based performance test between a quic client and a quic server.
#[derive(Parser)]
#[command(author, version, about, long_about = None)]
pub struct CliArgs {
    #[command(subcommand)]
    pub command: Command,
}

/// The perf test can be run in either client mode or server mode.
#[derive(Subcommand)]
pub enum Command {
    Client(ClientArgs),
    Server(ServerArgs),
}

#[derive(Args)]
pub struct ClientArgs {
    #[command(flatten)]
    pub common: CommonArgs,
    /// The address of the quic perf server to which we send messages.
    #[arg(short, long, value_name = "ADDR:PORT", required = true)]
    pub connect: SocketAddr,
}

#[derive(Args)]
pub struct ServerArgs {
    #[command(flatten)]
    pub common: CommonArgs,
}

#[derive(Debug, Args)]
pub struct CommonArgs {
    /// The address to bind to when receiving messages (use port 0 to auto-select).
    #[arg(short, long, value_name = "ADDR:PORT", default_value = "0.0.0.0:0")]
    pub bind: SocketAddr,
    /// Number of bytes to send to the quic peer.
    #[arg(short, long, value_name = "N", default_value = "1024")]
    pub num_bytes: usize,
    /// Path to store the QUIC performance metrics in standard sqlog format.
    #[arg(
        short,
        long,
        value_name = "PATH",
        default_value = "./qperf-trace.sqlog"
    )]
    pub sqlog_path: PathBuf,
    /// The initial RTT to set in new connections.
    #[arg(short, long, value_name = "MSEC")]
    pub initial_rtt_msec: Option<u64>,
    /// The congestion control algorithm to set in new connections.
    #[arg(
        short = 'a',
        long,
        value_enum,
        value_name = "CCALG",
        default_value = "cubic"
    )]
    pub cc_algorithm: CongestionControlAlgorithm,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum CongestionControlAlgorithm {
    Bbr,
    Cubic,
    Reno,
}

impl From<CongestionControlAlgorithm> for quiche::CongestionControlAlgorithm {
    fn from(value: CongestionControlAlgorithm) -> Self {
        match value {
            CongestionControlAlgorithm::Bbr => quiche::CongestionControlAlgorithm::Bbr2Gcongestion,
            CongestionControlAlgorithm::Cubic => quiche::CongestionControlAlgorithm::CUBIC,
            CongestionControlAlgorithm::Reno => quiche::CongestionControlAlgorithm::Reno,
        }
    }
}

/// Create a new quic config. Both the client and server should use this to
/// ensure protocol alignment.
pub fn init_quic_config(args: &CommonArgs) -> anyhow::Result<Config> {
    // Synchronize the client and server protocol versions.
    let mut config = Config::new(quiche::PROTOCOL_VERSION)?;
    config.set_application_protos(&[b"quic-perf-test-shadow"])?;

    // Bypass verification checks to allow self-signed certificates.
    config.verify_peer(false);

    // Set the congestion control algorithm.
    config.set_cc_algorithm(args.cc_algorithm.into());

    // Allow stream data to be transferred.
    const N_STREAMS: u64 = 1000;
    config.set_initial_max_streams_bidi(N_STREAMS);
    config.set_initial_max_streams_uni(N_STREAMS);
    const MAX_WINDOW: u64 = 64 * 1024 * 1024; // 64 MiB
    config.set_initial_max_data(MAX_WINDOW);
    config.set_initial_max_stream_data_bidi_local(MAX_WINDOW);
    config.set_initial_max_stream_data_bidi_remote(MAX_WINDOW);
    config.set_initial_max_stream_data_uni(MAX_WINDOW);

    // No need to support session resumption.
    config.set_disable_active_migration(true);

    // After our transfer finishes, close the idle connection.
    config.set_max_idle_timeout(1_000); // 1 sec

    if let Some(msec) = args.initial_rtt_msec {
        config.set_initial_rtt(Duration::from_millis(msec));
    }

    Ok(config)
}

/// Sets quic to store qlogs in the path specified in the env var `QLOGDIR` or
/// else in the local directory if `QLOGDIR` is not set.
pub fn enable_quic_qlog(
    conn: &mut Connection,
    sqlog_path: PathBuf,
    role: &str,
) -> std::io::Result<()> {
    // Create the file.
    let file = std::fs::File::create(sqlog_path)?;

    // Configure the connection to store performance stats in the file.
    const QLOG_BUF_CAPACITY: usize = 8 * 1024 * 1024;
    conn.set_qlog(
        Box::new(BufWriter::with_capacity(QLOG_BUF_CAPACITY, file)),
        format!("{role}-trace"),
        format!("Quic {role} perf test"),
    );

    Ok(())
}
