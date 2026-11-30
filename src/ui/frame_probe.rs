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

/// When the recording started, in seconds since launch; set once.
static RECORD_T0: std::sync::OnceLock<f64> = std::sync::OnceLock::new();

/// Dev aid: `OPENBOOK_DEMO_STEPS="0:0:1,4:2:2,8:10:5"` steps the heatmap's min
/// size and the ladder grouping over the recording (`secs:min_size:group`,
/// seconds from the recording start; the first step holds before it).
pub(super) fn demo_step() -> Option<(f64, u32)> {
    use std::sync::OnceLock;
    static STEPS: OnceLock<Vec<(f64, f64, u32)>> = OnceLock::new();
    let steps = STEPS.get_or_init(|| {
        std::env::var("OPENBOOK_DEMO_STEPS")
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| {
                let mut it = s.split(':').map(str::trim);
                Some((
                    it.next()?.parse().ok()?,
                    it.next()?.parse().ok()?,
                    it.next()?.parse().ok()?,
                ))
            })
            .collect()
    });
    let first = steps.first()?;
    let t = RECORD_T0.get().map_or(f64::NEG_INFINITY, |t0| {
        PROCESS_START
            .get_or_init(Instant::now)
            .elapsed()
            .as_secs_f64()
            - t0
    });
    let cur = steps.iter().rev().find(|s| s.0 <= t).unwrap_or(first);
    Some((cur.1, cur.2))
}

static PROCESS_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Seconds since the recording started, once it has.
pub(super) fn record_elapsed() -> Option<f64> {
    let t0 = RECORD_T0.get()?;
    Some(PROCESS_START.get()?.elapsed().as_secs_f64() - t0)
}

/// Dev aid: `OPENBOOK_DEMO_SWITCH="1.5:4:eth:ALL:ETH"` types `eth` into the
/// picker from 1.5 s into the recording, then opens `ALL:ETH` at 4 s.
/// Returns the query to show so far and, once due, the market to open.
pub(super) fn demo_switch(t: f64) -> Option<(String, Option<String>)> {
    let raw = std::env::var("OPENBOOK_DEMO_SWITCH").ok()?;
    let mut it = raw.splitn(4, ':');
    let a: f64 = it.next()?.parse().ok()?;
    let b: f64 = it.next()?.parse().ok()?;
    let query = it.next()?;
    let market = it.next()?;
    if t < a {
        return None;
    }
    let typed = (((t - a) / 0.18) as usize + 1).min(query.len());
    Some((
        query[..typed].to_string(),
        (t >= b).then(|| market.to_string()),
    ))
}

/// Dev aid: `OPENBOOK_RECORD=/path/out.mov` records the window to video with
/// ffmpeg, starting after `OPENBOOK_RECORD_START` seconds (default 20) once
/// the market trades at least `OPENBOOK_RECORD_MIN_RATE` times a second over
/// 10 s, and lasting `OPENBOOK_RECORD_SECS` (default 20), then quits. Gives up
/// after `OPENBOOK_RECORD_GIVE_UP` seconds (default 600) without starting.
/// Frames are placed by capture time, so a slow frame repeats rather than
/// speeding up the clip.
pub(super) fn record_tick(ctx: &eframe::egui::Context, started: Instant, trades_per_sec: f64) {
    use eframe::egui::{ScreenshotCallback, ViewportCommand};
    use std::sync::mpsc::{sync_channel, SyncSender};
    use std::sync::{Mutex, OnceLock};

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
    let min_rate = env_f("OPENBOOK_RECORD_MIN_RATE", 0.0);
    // `OPENBOOK_RECORD_FPS`, default 60.
    let fps = env_f("OPENBOOK_RECORD_FPS", 60.0);
    let give_up = env_f("OPENBOOK_RECORD_GIVE_UP", 600.0);
    let now = PROCESS_START
        .get_or_init(|| started)
        .elapsed()
        .as_secs_f64();
    ctx.request_repaint();
    if RECORD_T0.get().is_none() {
        if now < start || trades_per_sec < min_rate {
            static LAST_LOG: Mutex<f64> = Mutex::new(0.0);
            let mut last = LAST_LOG.lock().unwrap();
            if now - *last >= 5.0 {
                *last = now;
                eprintln!("record: waiting t={now:.0}s rate={trades_per_sec:.1}/s");
            }
            if now >= give_up {
                eprintln!("record: gave up, market too quiet");
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            return;
        }
        let _ = RECORD_T0.set(now);
        eprintln!("record: start at t={now:.0}s rate={trades_per_sec:.1}/s");
    }
    let t = now - RECORD_T0.get().copied().unwrap_or(now);
    let rec = REC.get_or_init(|| {
        let (tx, rx) = sync_channel::<Shot>(6);
        let handle = std::thread::spawn(move || {
            let mut child: Option<std::process::Child> = None;
            let mut size = [0, 0];
            let mut written: i64 = 0;
            let mut unique: i64 = 0;
            for (t, sz, rgb) in rx {
                if child.is_none() {
                    size = sz;
                    child = std::process::Command::new("ffmpeg")
                        .args(["-y", "-loglevel", "error", "-f", "rawvideo"])
                        .args(["-pix_fmt", "rgb24", "-s", &format!("{}x{}", sz[0], sz[1])])
                        .args([
                            "-r",
                            &format!("{fps}"),
                            "-i",
                            "-",
                            "-c:v",
                            "h264_videotoolbox",
                        ])
                        .args(["-b:v", "100M", "-profile:v", "high", "-g", "60"])
                        .args(["-pix_fmt", "yuv420p"])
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
                let idx = (t * fps).round() as i64;
                if written <= idx {
                    unique += 1;
                }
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
            eprintln!("record: wrote {written} frames, {unique} unique");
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
        // Pending screenshot callbacks still hold senders and only run on
        // this thread, so wait for ffmpeg elsewhere.
        if rec.tx.lock().unwrap().take().is_some() {
            if let Some(h) = rec.done.lock().unwrap().take() {
                let c = ctx.clone();
                std::thread::spawn(move || {
                    let _ = h.join();
                    c.send_viewport_cmd(ViewportCommand::Close);
                    c.request_repaint();
                });
            }
        }
        return;
    }
    let mut last = rec.last_ask.lock().unwrap();
    if t - *last < 1.0 / fps * 0.9 {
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
