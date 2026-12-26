use clap::{Parser, Subcommand};
use std::{
    io::{self, Write},
    path::PathBuf,
};
use traffic_stats::rpc;

#[derive(Parser)]
#[command(
    name = "traffic-stats-rpc",
    version = traffic_stats::VERSION,
    about = "Traffic Stats rpcd plugin"
)]
struct Args {
    #[arg(long, default_value = "/var/run/traffic-stats.json")]
    runtime_file: PathBuf,
    #[arg(long, default_value = "/etc/init.d/traffic-stats")]
    service_script: String,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    List,
    Call { method: String },
}

fn main() -> io::Result<()> {
    unsafe {
        libc::umask(0o077);
    }
    let args = Args::parse();
    let response = match args.action {
        Action::List => rpc::schema(),
        Action::Call { method } => rpc::call(
            &method,
            io::stdin().lock(),
            &args.runtime_file,
            &args.service_script,
        ),
    };
    writeln!(io::stdout().lock(), "{}", rpc::encode(&response))
}
