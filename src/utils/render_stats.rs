// SPDX-License-Identifier: GPL-3.0-only

//! What drawing costs, logged once per second with `COSMIC_RENDER_STATS=1`.

use super::env::bool_var;
use smithay::backend::renderer::gles::stats::Stats;
use std::{
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

static ENABLED: LazyLock<bool> = LazyLock::new(|| bool_var("COSMIC_RENDER_STATS").unwrap_or(false));
/// Nanoseconds of the main thread for frame callbacks and the feedback after a frame
static CALLBACKS: AtomicU64 = AtomicU64::new(0);

/// Time that this thread was running. Waiting does not count.
fn cpu_time() -> Duration {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// Count what `f` takes on the main thread after a frame was drawn.
pub fn callbacks<T>(f: impl FnOnce() -> T) -> T {
    if !*ENABLED {
        return f();
    }
    let start = cpu_time();
    let res = f();
    let time = cpu_time().saturating_sub(start);
    CALLBACKS.fetch_add(time.as_nanos() as u64, Ordering::Relaxed);
    res
}

/// The parts of a frame, in this order
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// Collect what is on the output, with uploads and imports
    Elements,
    /// Draw it, or find that nothing has changed
    Draw,
    /// Hand the frame to the display
    Queue,
    /// Everything after that
    Rest,
}

/// The cost of the frames of one output
#[derive(Debug)]
pub struct RenderStats {
    since: Instant,
    before: Stats,
    callbacks: u64,
    redraws: u32,
    elements: usize,
    last: Duration,
    parts: [Duration; 4],
}

impl RenderStats {
    /// `None` if they are not wanted
    pub fn new() -> Option<Self> {
        ENABLED.then(|| RenderStats {
            since: Instant::now(),
            before: Stats::now(),
            callbacks: CALLBACKS.load(Ordering::Relaxed),
            redraws: 0,
            elements: 0,
            last: Duration::ZERO,
            parts: [Duration::ZERO; 4],
        })
    }

    /// The thread starts with a frame.
    pub fn start(&mut self) {
        self.last = cpu_time();
    }

    pub fn elements(&mut self, count: usize) {
        self.elements += count;
    }

    pub fn done(&mut self, part: Part) {
        let now = cpu_time();
        self.parts[part as usize] += now.saturating_sub(self.last);
        self.last = now;
        if part == Part::Rest {
            self.redraws += 1;
            if self.since.elapsed() >= Duration::from_secs(1) {
                self.log();
            }
        }
    }

    /// The counters belong to the whole process, so other outputs are part of them.
    fn log(&mut self) {
        let seconds = self.since.elapsed().as_secs_f64();
        let count = Stats::now().since(&self.before);
        let callbacks = CALLBACKS.load(Ordering::Relaxed);
        let per_redraw = |value: f64| value / self.redraws.max(1) as f64;
        let ms = |part: Part| per_redraw(self.parts[part as usize].as_secs_f64() * 1000.0);
        // Always on, whatever is set for the log of the compositor
        tracing::warn!(
            target: "render_stats",
            "render stats: {:.1} s, {} redraws, {} frames drawn; per redraw: {:.1} elements, \
             {:.1} textures, {:.1} other draws, {:.1} fences, {:.1} waits, {:.1} uploads, \
             {:.1} imports, {:.1} binds; CPU ms: elements {:.2}, draw {:.2}, queue {:.2}, \
             rest {:.2}, callbacks {:.2}",
            seconds,
            self.redraws,
            count.frames,
            per_redraw(self.elements as f64),
            per_redraw(count.texture_draws as f64),
            per_redraw(count.other_draws as f64),
            per_redraw(count.fences as f64),
            per_redraw(count.waits as f64),
            per_redraw(count.uploads as f64),
            per_redraw(count.imports as f64),
            per_redraw(count.binds as f64),
            ms(Part::Elements),
            ms(Part::Draw),
            ms(Part::Queue),
            ms(Part::Rest),
            per_redraw(callbacks.wrapping_sub(self.callbacks) as f64 / 1e6),
        );
        if let Some(new) = RenderStats::new() {
            *self = new;
        }
    }
}
