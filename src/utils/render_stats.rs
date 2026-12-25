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
/// Nanoseconds of the main thread for frame callbacks
static CALLBACKS: AtomicU64 = AtomicU64::new(0);
/// Nanoseconds of the main thread to tell surfaces their output and buffer formats after a frame
static FEEDBACK: AtomicU64 = AtomicU64::new(0);

/// Time that this thread was running. Waiting does not count.
fn cpu_time() -> Duration {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// Count what `f` takes on the main thread to send frame callbacks.
pub fn callbacks<T>(f: impl FnOnce() -> T) -> T {
    count(&CALLBACKS, f)
}

/// Count what `f` takes on the main thread to tell surfaces their output and buffer formats.
pub fn feedback<T>(f: impl FnOnce() -> T) -> T {
    count(&FEEDBACK, f)
}

fn count<T>(counter: &AtomicU64, f: impl FnOnce() -> T) -> T {
    if !*ENABLED {
        return f();
    }
    let start = cpu_time();
    let res = f();
    let time = cpu_time().saturating_sub(start);
    counter.fetch_add(time.as_nanos() as u64, Ordering::Relaxed);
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
    /// Copy it for screenshots and recordings
    Capture,
    /// Tell the main thread about it
    Report,
    /// Free what was dropped, such as textures
    Cleanup,
}

/// How a frame came to the screen
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presented {
    /// With the refresh it was made for, or that is unknown
    InTime,
    /// One refresh later or more, but drawing started when it was hardly possible to make it. Frames
    /// are drawn at once, so this happens without a visible fault.
    StartedLate,
    /// One refresh later or more, as the GPU or the thread took too long
    Late,
}

impl Presented {
    /// All of these are points in time on the same clock, except for `refresh`.
    pub fn new(
        started: Duration,
        estimated: Duration,
        presented: Duration,
        refresh: Duration,
    ) -> Self {
        if estimated.is_zero() || presented <= estimated + refresh / 2 {
            Presented::InTime
        } else if estimated.saturating_sub(started) < refresh / 2 {
            Presented::StartedLate
        } else {
            Presented::Late
        }
    }
}

/// The cost of the frames of one output
#[derive(Debug)]
pub struct RenderStats {
    since: Instant,
    before: Stats,
    callbacks: u64,
    feedback: u64,
    redraws: u32,
    elements: usize,
    last: Duration,
    parts: [Duration; 6],
    captures: usize,
    presented: u32,
    late: u32,
    started_late: u32,
    waited: u32,
}

impl RenderStats {
    /// `None` if they are not wanted
    pub fn new() -> Option<Self> {
        ENABLED.then(|| RenderStats {
            since: Instant::now(),
            before: Stats::now(),
            callbacks: CALLBACKS.load(Ordering::Relaxed),
            feedback: FEEDBACK.load(Ordering::Relaxed),
            redraws: 0,
            elements: 0,
            last: Duration::ZERO,
            parts: [Duration::ZERO; 6],
            captures: 0,
            presented: 0,
            late: 0,
            started_late: 0,
            waited: 0,
        })
    }

    /// The thread starts with a frame.
    pub fn start(&mut self) {
        self.last = cpu_time();
    }

    pub fn elements(&mut self, count: usize) {
        self.elements += count;
    }

    pub fn captures(&mut self, count: usize) {
        self.captures += count;
    }

    /// A frame is on the screen. With `more` the next frame is wanted already. Without, there is
    /// nothing to do until an application or the user does something.
    pub fn presented(&mut self, how: Presented, more: bool) {
        self.presented += 1;
        self.late += (how == Presented::Late) as u32;
        self.started_late += (how == Presented::StartedLate) as u32;
        self.waited += !more as u32;
    }

    pub fn done(&mut self, part: Part) {
        let now = cpu_time();
        self.parts[part as usize] += now.saturating_sub(self.last);
        self.last = now;
        if part == Part::Cleanup {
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
        let feedback = FEEDBACK.load(Ordering::Relaxed);
        let per_redraw = |value: f64| value / self.redraws.max(1) as f64;
        let ms = |part: Part| per_redraw(self.parts[part as usize].as_secs_f64() * 1000.0);
        // Always on, whatever is set for the log of the compositor
        tracing::warn!(
            target: "render_stats",
            "render stats: {:.1} s, {} redraws, {} frames drawn; per redraw: {:.1} elements, \
             {:.1} textures, {:.1} other draws, {:.1} fences, {:.1} waits, {:.1} uploads, \
             {:.1} imports, {:.1} binds; CPU ms: elements {:.2}, draw {:.2}, queue {:.2}, \
             capture {:.2}, report {:.2}, cleanup {:.2}, callbacks {:.2}, \
             feedback {:.2}; {} captures; {} presented, {} of them late, {} started too late, \
             {} with nothing to draw next",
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
            ms(Part::Capture),
            ms(Part::Report),
            ms(Part::Cleanup),
            per_redraw(callbacks.wrapping_sub(self.callbacks) as f64 / 1e6),
            per_redraw(feedback.wrapping_sub(self.feedback) as f64 / 1e6),
            self.captures,
            self.presented,
            self.late,
            self.started_late,
            self.waited,
        );
        if let Some(new) = RenderStats::new() {
            *self = new;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Presented;
    use std::time::Duration;

    #[test]
    fn late_frames() {
        let ms = Duration::from_millis;
        let refresh = ms(11);
        let how = |started, estimated, presented| {
            Presented::new(ms(started), ms(estimated), ms(presented), refresh)
        };
        assert_eq!(how(1000, 1011, 1011), Presented::InTime);
        assert_eq!(how(1000, 1011, 1010), Presented::InTime);
        assert_eq!(how(1000, 1011, 1022), Presented::Late);
        assert_eq!(how(1009, 1011, 1022), Presented::StartedLate);
        // The refresh was over before drawing started.
        assert_eq!(how(1012, 1011, 1022), Presented::StartedLate);
        assert_eq!(how(1000, 0, 1022), Presented::InTime);
    }
}
