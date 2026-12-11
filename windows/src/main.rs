use iostreamer::app::{IoStreamerApp, LaunchOptions};
use iostreamer::protocol::DEFAULT_STREAM_PORT;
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

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "iostreamer=info,wgpu=warn".into()),
        )
        .init();

    let opts = parse_args();
    let event_loop = EventLoop::new()?;
    let mut app = IoStreamerApp::new(opts);
    event_loop.run_app(&mut app)?;
    Ok(())
}
