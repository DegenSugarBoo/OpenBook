//! Opt-in frame timing: `OPENBOOK_FRAME_STATS=1` prints one line every 10 s.
//!
//! `cpu` is eframe's own measure of the previous frame (UI code, layout,
//! tessellation and the paint call; not time the GPU spends drawing).
//! `interval` is the time between frames, which shows dropped frames.

use std::time::{Duration, Instant};

const REPORT_EVERY: Duration = Duration::from_secs(10);

pub(super) struct FrameProbe {
    cpu_ms: Vec<f32>,
    interval_ms: Vec<f32>,
    last_frame: Option<Instant>,
    last_report: Instant,
}

impl FrameProbe {
    pub fn from_env() -> Option<Self> {
        std::env::var_os("OPENBOOK_FRAME_STATS").map(|_| Self {
            cpu_ms: Vec::with_capacity(1024),
            interval_ms: Vec::with_capacity(1024),
            last_frame: None,
            last_report: Instant::now(),
        })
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
            let stalls = self.interval_ms.iter().filter(|&&v| v > 10.0).count();
            let cpu = summary(&mut self.cpu_ms);
            let iv = summary(&mut self.interval_ms);
            eprintln!(
                "frame-stats fps={:.1} cpu_ms p50={:.2} p95={:.2} p99={:.2} max={:.2} \
                 interval_ms p50={:.2} p99={:.2} max={:.2} frames={frames} stalls>10ms={stalls}",
                frames as f32 / secs,
                cpu[0],
                cpu[1],
                cpu[2],
                cpu[3],
                iv[0],
                iv[2],
                iv[3],
            );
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

/// Dev aid: `OPENBOOK_RECORD=/path/out.mov` records the window to video with
/// ffmpeg, starting after `OPENBOOK_RECORD_START` seconds (default 20) and
/// lasting `OPENBOOK_RECORD_SECS` (default 20), then quits. Frames are placed
/// by capture time, so a slow frame repeats rather than speeding up the clip.
pub(super) fn record_tick(ctx: &eframe::egui::Context, started: Instant) {
    use eframe::egui::{ScreenshotCallback, ViewportCommand};
    use std::sync::mpsc::{sync_channel, SyncSender};
    use std::sync::{Mutex, OnceLock};

    const FPS: f64 = 30.0;
    /// Capture time, pixel size, RGB bytes.
    type Shot = (f64, [usize; 2], Vec<u8>);
    struct Rec {
        tx: Mutex<Option<SyncSender<Shot>>>,
        last_ask: Mutex<f64>,
        done: Mutex<Option<std::thread::JoinHandle<()>>>,
    }
    static REC: OnceLock<Option<Rec>> = OnceLock::new();
    let env_f = |k: &str, d: f64| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let Some(path) = std::env::var_os("OPENBOOK_RECORD") else {
        return;
    };
    let start = env_f("OPENBOOK_RECORD_START", 20.0);
    let len = env_f("OPENBOOK_RECORD_SECS", 20.0);
    let t = started.elapsed().as_secs_f64() - start;
    ctx.request_repaint();
    if t < 0.0 {
        return;
    }
    let rec = REC.get_or_init(|| {
        let (tx, rx) = sync_channel::<Shot>(6);
        let handle = std::thread::spawn(move || {
            let mut child: Option<std::process::Child> = None;
            let mut size = [0, 0];
            let mut written: i64 = 0;
            for (t, sz, rgb) in rx {
                if child.is_none() {
                    size = sz;
                    child = std::process::Command::new("ffmpeg")
                        .args(["-y", "-loglevel", "error", "-f", "rawvideo"])
                        .args(["-pix_fmt", "rgb24", "-s", &format!("{}x{}", sz[0], sz[1])])
                        .args(["-r", "30", "-i", "-", "-c:v", "prores_videotoolbox"])
                        .args(["-profile:v", "hq", "-pix_fmt", "yuv422p10le"])
                        .arg(&path)
                        .stdin(std::process::Stdio::piped())
                        .spawn()
                        .ok();
                }
                if sz != size {
                    continue;
                }
                let Some(stdin) = child.as_mut().and_then(|c| c.stdin.as_mut()) else {
                    break;
                };
                use std::io::Write;
                let idx = (t * FPS).round() as i64;
                while written <= idx {
                    if stdin.write_all(&rgb).is_err() {
                        break;
                    }
                    written += 1;
                }
            }
            if let Some(mut c) = child {
                drop(c.stdin.take());
                let _ = c.wait();
            }
            eprintln!("record: wrote {written} frames");
        });
        Some(Rec {
            tx: Mutex::new(Some(tx)),
            last_ask: Mutex::new(-1.0),
            done: Mutex::new(Some(handle)),
        })
    });
    let Some(rec) = rec else { return };
    if t >= len {
        // Finish: close the pipe, wait for ffmpeg, quit.
        if rec.tx.lock().unwrap().take().is_some() {
            if let Some(h) = rec.done.lock().unwrap().take() {
                let _ = h.join();
            }
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        return;
    }
    let mut last = rec.last_ask.lock().unwrap();
    if t - *last < 1.0 / FPS * 0.9 {
        return;
    }
    *last = t;
    let Some(tx) = rec.tx.lock().unwrap().clone() else {
        return;
    };
    ctx.send_viewport_cmd(ViewportCommand::Screenshot(ScreenshotCallback::new(
        move |img| {
            let mut rgb = Vec::with_capacity(img.pixels.len() * 3);
            for p in &img.pixels {
                rgb.extend_from_slice(&[p.r(), p.g(), p.b()]);
            }
            let _ = tx.try_send((t, img.size, rgb));
        },
    )));
}
