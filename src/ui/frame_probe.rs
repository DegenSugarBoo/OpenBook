//! Opt-in frame timing: `OPENBOOK_FRAME_STATS=1` prints one line every 10 s.
//!
//! `ui` is OpenBook's own frame code (every pane's layout and painting),
//! timed here. `egui_cpu` is eframe's measure of the previous frame: `ui`
//! plus tessellation and the paint call. On macOS that paint call also blocks
//! for the next swapchain image, i.e. it includes waiting for vsync, so it
//! reads several ms even when the app does little. `interval` is the time
//! between frames, which shows dropped frames.

use std::time::{Duration, Instant};

const REPORT_EVERY: Duration = Duration::from_secs(10);

pub(super) struct FrameProbe {
    ui_ms: Vec<f32>,
    cpu_ms: Vec<f32>,
    interval_ms: Vec<f32>,
    last_frame: Option<Instant>,
    last_report: Instant,
}

impl FrameProbe {
    pub fn from_env() -> Option<Self> {
        std::env::var_os("OPENBOOK_FRAME_STATS").map(|_| Self {
            ui_ms: Vec::with_capacity(1024),
            cpu_ms: Vec::with_capacity(1024),
            interval_ms: Vec::with_capacity(1024),
            last_frame: None,
            last_report: Instant::now(),
        })
    }

    /// Time spent in OpenBook's frame code this frame.
    pub fn on_ui(&mut self, d: Duration) {
        self.ui_ms.push(d.as_secs_f32() * 1e3);
    }

    pub fn on_frame(&mut self, prev_cpu_s: Option<f32>) {
        let now = Instant::now();
        if let Some(cpu) = prev_cpu_s {
            self.cpu_ms.push(cpu * 1e3);
        }
        if let Some(last) = self.last_frame {
            self.interval_ms
                .push(now.duration_since(last).as_secs_f32() * 1e3);
        }
        self.last_frame = Some(now);
        if now.duration_since(self.last_report) >= REPORT_EVERY && !self.cpu_ms.is_empty() {
            let secs = now.duration_since(self.last_report).as_secs_f32();
            let frames = self.interval_ms.len();
            let ui = summary(&mut self.ui_ms);
            let cpu = summary(&mut self.cpu_ms);
            let iv = summary(&mut self.interval_ms);
            // A stall is a frame that took over 1.5× the typical interval
            // (a missed vsync), not merely one longer than 10 ms.
            let stall_ms = iv[0] * 1.5;
            let stalls = self.interval_ms.iter().filter(|&&v| v > stall_ms).count();
            eprintln!(
                "frame-stats fps={:.1} ui_ms p50={:.2} p95={:.2} p99={:.2} max={:.2} \
                 egui_cpu_ms p50={:.2} p95={:.2} p99={:.2} max={:.2} \
                 interval_ms p50={:.2} p99={:.2} max={:.2} frames={frames} stalls={stalls}",
                frames as f32 / secs,
                ui[0],
                ui[1],
                ui[2],
                ui[3],
                cpu[0],
                cpu[1],
                cpu[2],
                cpu[3],
                iv[0],
                iv[2],
                iv[3],
            );
            self.ui_ms.clear();
            self.cpu_ms.clear();
            self.interval_ms.clear();
            self.last_report = now;
        }
    }
}

/// [p50, p95, p99, max]; sorts in place.
pub(super) fn summary(v: &mut [f32]) -> [f32; 4] {
    if v.is_empty() {
        return [0.0; 4];
    }
    v.sort_unstable_by(|a, b| a.total_cmp(b));
    let at = |q: f32| v[((v.len() - 1) as f32 * q).round() as usize];
    [at(0.5), at(0.95), at(0.99), v[v.len() - 1]]
}

/// Dev aid: `OPENBOOK_SNAPSHOT=/path/out.ppm` saves one frame after
/// `OPENBOOK_SNAPSHOT_SECS` (default 15) seconds, then quits.
/// `OPENBOOK_SNAPSHOT_PICKER=query` opens the market picker first.
pub(super) fn snapshot_tick(ctx: &eframe::egui::Context, started: Instant) {
    use eframe::egui::{ScreenshotCallback, ViewportCommand};
    use std::sync::atomic::{AtomicBool, Ordering};
    static ASKED: AtomicBool = AtomicBool::new(false);
    let Some(path) = std::env::var_os("OPENBOOK_SNAPSHOT") else {
        return;
    };
    let secs: u64 = std::env::var("OPENBOOK_SNAPSHOT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(15);
    if started.elapsed() >= Duration::from_secs(secs) && !ASKED.swap(true, Ordering::Relaxed) {
        let c = ctx.clone();
        ctx.send_viewport_cmd(ViewportCommand::Screenshot(ScreenshotCallback::new(
            move |img| {
                let [w, h] = img.size;
                let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
                for p in &img.pixels {
                    out.extend_from_slice(&[p.r(), p.g(), p.b()]);
                }
                let _ = std::fs::write(&path, out);
                c.send_viewport_cmd(ViewportCommand::Close);
                c.request_repaint();
            },
        )));
    }
    ctx.request_repaint_after(Duration::from_millis(200));
}
