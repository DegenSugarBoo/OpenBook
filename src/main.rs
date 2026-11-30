mod heatmap_ring;
mod market;
mod markets;
mod metrics;
mod micro;
mod models;
mod net;
mod ui;
mod workspace;

#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

pub use net::{spawn_market_task, spawn_ticker_task};

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

fn main() -> eframe::Result<()> {
    init_tracing();

    #[cfg(feature = "dhat-heap")]
    let _dhat_profiler = {
        let output_file = format!("dhat-heap-{}.json", std::process::id());
        tracing::info!(
            "dhat: heap profiling enabled, output file will be '{}' on clean exit",
            output_file
        );
        dhat::Profiler::builder().file_name(output_file).build()
    };

    /// `OPENBOOK_WINDOW=1120x630` sets the window size in points.
    fn window_size() -> [f32; 2] {
        std::env::var("OPENBOOK_WINDOW")
            .ok()
            .and_then(|v| {
                let (w, h) = v.split_once('x')?;
                Some([w.trim().parse().ok()?, h.trim().parse().ok()?])
            })
            .unwrap_or([1200.0, 800.0])
    }
    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size(window_size())
            .with_min_inner_size([800.0, 500.0])
            .with_title("Order Book Viewer"),
        ..Default::default()
    };
    // Benchmark mode: present without waiting for vsync, so the frame rate
    // shows how fast the app can actually render.
    let mut native_options = native_options;
    if std::env::var_os("OPENBOOK_NO_VSYNC").is_some() {
        native_options.wgpu_options.surface.present_mode =
            eframe::egui_wgpu::wgpu::PresentMode::AutoNoVsync;
    }

    eframe::run_native(
        "Order Book Viewer",
        native_options,
        Box::new(|cc| Ok(Box::new(ui::OrderBookApp::new(cc)))),
    )
}
