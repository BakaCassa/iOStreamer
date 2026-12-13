#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use iostreamer::app::{IoStreamerApp, LaunchOptions};
use iostreamer::protocol::DEFAULT_STREAM_PORT;
#[cfg(not(debug_assertions))]
use iostreamer::settings::AppSettings;
use iostreamer::source::SourceType;
use winit::event_loop::EventLoop;

fn parse_args() -> LaunchOptions {
    let mut opts = LaunchOptions::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--tcp-listen" => {
                let bind = args
                    .next()
                    .unwrap_or_else(|| format!("0.0.0.0:{DEFAULT_STREAM_PORT}"));
                opts.initial_source = SourceType::TcpListen { bind_addr: bind };
            }
            "--tcp-connect" => {
                if let Some(addr) = args.next() {
                    opts.initial_source = SourceType::TcpConnect { addr };
                }
            }
            "--ble-auto" => {
                opts.auto_start_ble = true;
            }
            _ => {}
        }
    }
    opts
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "iostreamer=info,wgpu=error,wgpu_hal=error".into());

    #[cfg(debug_assertions)]
    {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    #[cfg(not(debug_assertions))]
    {
        let log_dir = AppSettings::data_dir();
        let _ = std::fs::create_dir_all(&log_dir);
        let log_path = log_dir.join("iostreamer.log");
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(log_path)
        {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(file))
                .init();
        }
    }
}

fn main() -> anyhow::Result<()> {
    init_logging();

    let opts = parse_args();
    let event_loop = EventLoop::new()?;
    let mut app = IoStreamerApp::new(opts);
    event_loop.run_app(&mut app)?;
    Ok(())
}
