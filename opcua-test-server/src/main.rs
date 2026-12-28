//! Standalone OPC UA test server, for a real device to dial.
//!
//! ```sh
//! cargo run -p opcua-test-server --target host-tuple -- --bind 0.0.0.0 --host 192.168.1.20
//! ```
//!
//! For host-only work you do not need this at all: `gateway-opcua`'s tests and
//! its `local_gateway` example start the same server in-process.
//!
//! Fault injection is a line-oriented command channel on stdin, so a harness
//! (or a person) can drive it without a restart:
//!
//! ```text
//! fault on | fault off   set/clear the Bad StatusCode on Line1.Faulty
//! freeze   | thaw        stop/resume value updates
//! quit                   shut down
//! ```

use std::net::IpAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{anyhow, bail, Context, Result};
use opcua_test_server::{
    catalogue, export, perf_tags, Churn, Options, Profile, TestServer, DEFAULT_PATH, DEFAULT_PORT,
};
use tokio::io::{AsyncBufReadExt, BufReader};

const USAGE: &str = "\
usage: opcua-test-server [OPTIONS]

  --bind ADDR            address to listen on              (default 0.0.0.0)
  --port PORT            TCP port                          (default 4855)
  --path PATH            endpoint path                     (default /ergousha/test)
  --host NAME            host name in the endpoint         (default: the bind address)
  --profile NAME         contract | perf                   (default contract)
  --tags N               tag count for --profile perf      (default 250)
  --churn PRESET         steady | normal | burst           (default normal)
  --control-port PORT    opt-in HTTP control & stats port
  --dump-tags PATH       export CSV/JSON tag list and exit";

struct Cli {
    options: Options,
    dump_tags: Option<PathBuf>,
}

fn parse_args() -> Result<Cli> {
    let mut options = Options {
        bind: "0.0.0.0".parse().expect("valid address"),
        port: DEFAULT_PORT,
        path: DEFAULT_PATH.to_string(),
        ..Options::default()
    };
    let mut dump_tags = None;
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| anyhow!("{flag} needs a value"));
        match flag.as_str() {
            "--bind" => options.bind = value()?.parse::<IpAddr>().context("--bind")?,
            "--port" => options.port = value()?.parse().context("--port")?,
            "--path" => options.path = value()?,
            "--host" => options.advertised_host = Some(value()?),
            "--profile" => options.profile = value()?.parse::<Profile>().context("--profile")?,
            "--tags" => options.tags = value()?.parse().context("--tags")?,
            "--churn" => options.churn = value()?.parse::<Churn>().context("--churn")?,
            "--control-port" => {
                options.control_port = Some(value()?.parse().context("--control-port")?)
            }
            "--dump-tags" => dump_tags = Some(PathBuf::from(value()?)),
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }
    Ok(Cli { options, dump_tags })
}

async fn run() -> Result<()> {
    let cli = parse_args()?;
    if let Some(path) = cli.dump_tags {
        let tags = match cli.options.profile {
            Profile::Contract => export::from_contract(),
            Profile::Perf => export::from_perf(&perf_tags(cli.options.tags)),
        };
        let is_json = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        let rendered = if is_json {
            export::format_json(&tags)?
        } else {
            export::format_csv(&tags)
        };
        std::fs::write(&path, rendered)
            .with_context(|| format!("writing tag export to {}", path.display()))?;
        println!("exported {} tags to {}", tags.len(), path.display());
        return Ok(());
    }

    let profile = cli.options.profile;
    let server = TestServer::start(cli.options).await?;

    println!("serving {} (profile={profile})", server.endpoint());
    println!(
        "namespace {:?} = ns {}",
        catalogue::NAMESPACE_URI,
        server.namespace_index()
    );
    if let Some(cp) = server.control_port() {
        println!("control http port {cp}");
    }
    if profile == Profile::Contract {
        for tag in catalogue::tags() {
            let marker = if tag.present { "" } else { " (not created)" };
            println!(
                "  ns={};s={:<20} {:>5} ms  {}{marker}",
                server.namespace_index(),
                tag.address,
                tag.scan_rate_ms,
                tag.proves
            );
        }
    } else {
        println!("  {} perf tags ready", server.stats().tag_count);
    }
    // A harness waits for this line rather than sleeping a guessed interval.
    println!("READY");

    // No `tokio::signal::ctrl_c()`: the workspace patches
    // `signal-hook-registry` with a stub (signals do not exist on ESP-IDF), so
    // it would fail at once. SIGINT's default action ends the process anyway.
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let cmd = line.trim().to_ascii_lowercase();
                match cmd.as_str() {
                    "fault on" => server.set_fault(true),
                    "fault off" => server.set_fault(false),
                    "freeze" => server.set_frozen(true),
                    "thaw" => server.set_frozen(false),
                    "quit" => break,
                    "" => {}
                    _ if cmd.starts_with("churn ") => {
                        match cmd["churn ".len()..].parse::<Churn>() {
                            Ok(preset) => server.set_churn(preset),
                            Err(e) => eprintln!("{e}"),
                        }
                    }
                    other => eprintln!("unknown command {other:?}"),
                }
            }
            // stdin closed (e.g. `< /dev/null`): keep serving without the
            // command channel rather than dying with it.
            Ok(None) | Err(_) => std::future::pending::<()>().await,
        }
    }

    server.stop().await;
    Ok(())
}

fn main() -> ExitCode {
    // `opcua_crypto` logs an ERROR on every start because there is no
    // certificate — correct and irrelevant at security `None`, and alarming
    // to anyone reading the output for the first time.
    env_logger::Builder::from_env(
        env_logger::Env::default()
            .default_filter_or("info,opcua_server=warn,opcua_crypto=off,tracing::span=warn"),
    )
    .init();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    match runtime.block_on(run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}
