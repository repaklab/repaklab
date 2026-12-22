//! The render pool: worker threads with a priority queue for frame images and thumbnails.

use repak_lab::render::Image12;
use repak_lab::render::pnr::Noise;
use repak_lab::roll::denoise;

use super::*;

pub(super) struct Job {
    pub(super) prio: u8,
    pub(super) seq: u64,
    pub(super) epoch: u64,
    pub(super) uid: u64,
    pub(super) bepoch: u64,
    pub(super) level: Level,
    pub(super) bx: FrameBox,
    pub(super) orient: Orient,
    pub(super) ctx: Arc<Ctx>,
    /// Kodak's rendering with this roll balance (generation, balance), else plain.
    pub(super) kodak: Option<(u64, Arc<Bal>)>,
    /// Remove dust and scratches with the IR plane (`ctx.ir`).
    pub(super) ir: bool,
    /// The adjustments to apply and the entry's adjustment generation when queued.
    pub(super) adjust: Adjust,
    pub(super) aepoch: u64,
    /// The film's speed (noise reduction).
    pub(super) iso: Option<u32>,
}

struct Queue {
    jobs: Mutex<Vec<Job>>,
    cv: Condvar,
    stop: AtomicBool,
}

/// Worker threads with a priority queue; dropping it stops them (they check every 200 ms).
pub(super) struct Pool {
    q: Arc<Queue>,
}

impl Pool {
    pub(super) fn start(tx: &SyncSender<Msg>) -> Pool {
        let q = Arc::new(Queue {
            jobs: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let n = std::thread::available_parallelism().map_or(2, |n| n.get()).saturating_sub(1).clamp(1, 4);
        for _ in 0..n {
            let (q, tx) = (q.clone(), tx.clone());
            std::thread::spawn(move || worker(&q, &tx));
        }
        Pool { q }
    }

    /// Queues a job; an older job for the same frame and level is replaced, and a new view job
    /// (priority 0) replaces any other view job.
    pub(super) fn push(&self, j: Job) {
        let Ok(mut v) = self.q.jobs.lock() else { return };
        v.retain(|o| !(o.uid == j.uid && o.level == j.level) && !(j.prio == 0 && o.prio == 0));
        v.push(j);
        self.q.cv.notify_one();
    }

    /// Thumbnails waiting in the queue: those of `first` (frames on screen in the contact sheet)
    /// before the rest, in their order there (the sheet scrolled; nothing is dropped, the film
    /// reel needs every thumbnail too).
    pub(super) fn prioritise(&self, first: &[u64]) {
        let Ok(mut v) = self.q.jobs.lock() else { return };
        for j in v.iter_mut().filter(|j| j.level == Level::Thumb) {
            match first.iter().position(|&u| u == j.uid) {
                Some(k) => (j.prio, j.seq) = (1, k as u64),
                None => j.prio = 2,
            }
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.q.stop.store(true, Ordering::Relaxed);
        self.q.cv.notify_all();
    }
}

/// The full-size planes of the job's frame for the noise reduction; the last ones are kept, so
/// moving its slider reads the strip once.
fn planes(job: &Job, patch: Option<&repak_lab::ir::Patch>, plain: bool) -> Result<Arc<Image12>, String> {
    let ctx = &job.ctx;
    let key = (job.uid, job.bepoch, plain, job.ir);
    if let Some(p) = ctx.planes.lock().ok().and_then(|c| c.as_ref().filter(|(k, _)| *k == key).map(|(_, p)| p.clone())) {
        return Ok(p);
    }
    let p = Arc::new(ctx.roll.planes12(&job.bx, &ctx.render, patch, plain).map_err(|e| e.to_string())?);
    if let Ok(mut c) = ctx.planes.lock() {
        *c = Some((key, p.clone()));
    }
    Ok(p)
}

fn worker(q: &Queue, tx: &SyncSender<Msg>) {
    while !q.stop.load(Ordering::Relaxed) {
        let job = {
            let Ok(mut v) = q.jobs.lock() else { return };
            match (0..v.len()).min_by_key(|&i| (v[i].prio, v[i].seq)) {
                Some(i) => v.swap_remove(i),
                None => {
                    let _ = q.cv.wait_timeout(v, Duration::from_millis(200));
                    continue;
                }
            }
        };
        let ctx = &job.ctx;
        let t0 = Instant::now();
        let scale = job.level.scale();
        let bgen = match (&job.kodak, &ctx.kd) {
            (Some((g, _)), Some(_)) => *g,
            _ => 0,
        };
        // The view keeps its image before the adjustments: a slider move re-runs only the
        // adjustments and the output step (docs/design/gui.md §7.8).
        // Thumbnails (1/8) are made without the noise reduction: grain does not show at that size.
        let noise = if job.level == Level::Thumb || !denoise::applies(&ctx.render) { Noise::OFF } else { job.adjust.noise_step(job.iso) };
        let step = match noise == Noise::OFF {
            true => NoiseKey::default(),
            false => NoiseKey { percent: job.adjust.noise, iso: noise.iso, grey_from: job.adjust.grey_from },
        };
        let key = (job.uid, job.bepoch, bgen, scale, job.ir, step);
        let cached = if job.level == Level::Thumb {
            None
        } else {
            ctx.prepared.lock().ok().and_then(|c| c.as_ref().filter(|(k, _)| *k == key).map(|(_, p)| p.clone()))
        };
        let hit = cached.is_some();
        let prep = match cached {
            Some(p) => Ok(p),
            None => {
                // The frame's cleaned pixels (made once per box geometry, then from the cleaner's cache).
                let patch = match export::ir_patch(&ctx.roll, ctx.ir.as_ref().filter(|_| job.ir), &job.bx) {
                    Ok(p) => p,
                    Err(err) => {
                        eprintln!("[render] {err}");
                        if tx.send(Msg::IrFailed { epoch: job.epoch, err }).is_err() {
                            return;
                        }
                        None
                    }
                };
                let text = |e: roll::RollError| e.to_string();
                let p = match (&job.kodak, &ctx.kd) {
                    (Some((_, bal)), Some(kd)) if noise != Noise::OFF => planes(&job, patch.as_deref(), false)
                        .and_then(|full| denoise::kodak12(&full, scale, &noise).map_err(text))
                        .and_then(|img| kd.balanced(&ctx.roll, &ctx.render, bal, &job.bx, img, scale))
                        .map(Prep::Kodak),
                    (Some((_, bal)), Some(kd)) => kd
                        .frame12(&ctx.roll, &ctx.render, &job.bx, scale, patch.as_deref())
                        .and_then(|img| kd.balanced(&ctx.roll, &ctx.render, bal, &job.bx, img, scale))
                        .map(Prep::Kodak),
                    _ if noise != Noise::OFF => planes(&job, patch.as_deref(), true)
                        .and_then(|full| denoise::plain_x(&full, &ctx.render, scale, &noise, &job.adjust).map_err(text))
                        .map(|(w, h, x)| Prep::Plain(w, h, x)),
                    _ => ctx
                        .roll
                        .frame_x_raw(&job.bx, &ctx.render, scale, patch.as_deref())
                        .map(|(w, h, x)| Prep::Plain(w, h, x))
                        .map_err(|e| e.to_string()),
                };
                p.map(|p| {
                    let p = Arc::new(p);
                    if job.level != Level::Thumb
                        && let Ok(mut c) = ctx.prepared.lock()
                    {
                        *c = Some((key, p.clone()));
                    }
                    p
                })
            }
        };
        let view = job.level != Level::Thumb;
        let res = prep.map(|p| match (&*p, &ctx.kd) {
            (Prep::Kodak(img), Some(kd)) => {
                let hist = view.then(|| Arc::new(job.adjust.histogram12(&img.data, &kd.adjust_domain())));
                (kd.finish(&job.bx, img.clone(), job.orient, &job.adjust, scale), hist)
            }
            (Prep::Plain(w, h, x), _) => {
                let hist = view.then(|| Arc::new(job.adjust.histogram_display(x, &ctx.render)));
                (roll::x_to_rgb8(&ctx.render, &job.bx, *w, *h, x.clone(), job.orient, &job.adjust, scale), hist)
            }
            (Prep::Kodak(_), None) => unreachable!("Kodak image without Kodak data"),
        });
        if job.level != Level::Thumb {
            eprintln!(
                "[render] {:?} view, {}{}: {:.0} ms",
                job.level,
                if bgen != 0 { "Kodak" } else { "plain" },
                if hit { ", adjustments only" } else { "" },
                t0.elapsed().as_secs_f32() * 1000.0
            );
        }
        let msg = match res {
            Ok((img, hist)) => Msg::Frame {
                epoch: job.epoch,
                uid: job.uid,
                bepoch: job.bepoch,
                aepoch: job.aepoch,
                adj: Box::new((job.adjust, job.bx.red_eyes)),
                level: job.level,
                bgen,
                buf: SharedPixelBuffer::clone_from_slice(&img.rgb, img.w as u32, img.h as u32),
                hist,
            },
            Err(e) => Msg::FrameFailed { epoch: job.epoch, err: e },
        };
        if tx.send(msg).is_err() {
            return;
        }
    }
}
