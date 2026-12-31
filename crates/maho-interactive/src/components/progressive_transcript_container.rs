//! Port of `components/progressive-transcript-container.ts`.
//!
//! senpi warms the deferred head from `setImmediate` macrotasks. A native renderer has no such
//! scheduler and must not widen the frame it is about to paint, so `render` returns the published
//! tail range and the host drives hydration by calling [`ProgressiveTranscriptContainer::warm_next_chunk`]
//! on its own loop — warming offscreen children into their width caches before publishing the full
//! transcript once.
//!
//! Child lines are not cached across paints. Tool cards, bash output, and other children mutate
//! in place without a new child set and without `invalidate`, so a second paint must call `render`
//! again or those updates never appear.
use std::cell::RefCell;
use std::rc::Rc;

use maho_tui::tui::{Component, Container};

pub const DEFAULT_TAIL_BUDGET: usize = 60;
pub const DEFAULT_WARM_CHUNK_SIZE: usize = 100;

const PENDING_FIRST_PAINT: usize = usize::MAX;

pub struct ProgressiveTranscriptOptions {
    pub tail_budget: usize,
    pub warm_chunk_size: usize,
    pub request_render: Rc<dyn Fn()>,
}

pub struct ProgressiveTranscriptContainer {
    children: Container,
    tail_budget: usize,
    warm_chunk_size: usize,
    request_render: Rc<dyn Fn()>,
    published_from: usize,
    warmed_from: usize,
    hydration_halted: bool,
    last_render_width: Option<usize>,
    in_render: bool,
    rearm_on_resize_suppressed: bool,
    deferred_resize_target_width: Option<usize>,
    deferred_resize_warmed_from: usize,
}

impl ProgressiveTranscriptContainer {
    pub fn new(options: ProgressiveTranscriptOptions) -> Self {
        Self {
            children: Container::new(),
            tail_budget: options.tail_budget,
            warm_chunk_size: options.warm_chunk_size,
            request_render: options.request_render,
            published_from: PENDING_FIRST_PAINT,
            warmed_from: PENDING_FIRST_PAINT,
            hydration_halted: false,
            last_render_width: None,
            in_render: false,
            rearm_on_resize_suppressed: false,
            deferred_resize_target_width: None,
            deferred_resize_warmed_from: 0,
        }
    }

    pub fn children_mut(&mut self) -> &mut Vec<Rc<RefCell<dyn Component>>> {
        &mut self.children.children
    }

    pub fn add_child(&mut self, component: Rc<RefCell<dyn Component>>) {
        self.children.add_child(component);
    }

    pub fn is_fully_hydrated(&self) -> bool {
        (self.published_from == 0 && self.warmed_from == 0) || self.hydration_halted
    }

    pub fn is_deferred_resize_warming(&self) -> bool {
        self.deferred_resize_target_width.is_some()
    }

    pub fn can_warm(&self) -> bool {
        if self.hydration_halted || self.warm_chunk_size == 0 || self.in_render {
            return false;
        }
        if self.deferred_resize_target_width.is_some() {
            return self.deferred_resize_warmed_from > 0;
        }
        !self.is_fully_hydrated()
            && self.warmed_from != PENDING_FIRST_PAINT
            && self.warmed_from > 0
            && self.last_render_width.is_some()
    }

    pub fn rearm(&mut self) {
        self.published_from = PENDING_FIRST_PAINT;
        self.warmed_from = PENDING_FIRST_PAINT;
        self.hydration_halted = false;
        self.deferred_resize_target_width = None;
        self.deferred_resize_warmed_from = 0;
    }

    pub fn set_rearm_on_resize_suppressed(&mut self, suppressed: bool) {
        self.rearm_on_resize_suppressed = suppressed;
    }

    /// Begins or retargets background resize warming for `width` without emitting an intermediate
    /// partial-tail frame (used in regular mode so superseded resizes write zero bytes and a single
    /// resize emits at most one scrollback replay). Returns `true` while warming is in progress.
    /// If `width` already matches `last_render_width`, cancels any pending resize warming and
    /// returns `false` so the caller can skip replaying scrollback.
    pub fn prepare_deferred_resize(&mut self, width: usize) -> bool {
        if self.last_render_width == Some(width) {
            self.cancel_deferred_resize();
            return false;
        }
        if self.deferred_resize_target_width == Some(width) {
            return self.deferred_resize_warmed_from > 0;
        }
        let total = self.children.children.len();
        if self.last_render_width.is_some()
            && self.is_fully_hydrated()
            && !self.hydration_halted
            && self.warm_chunk_size > 0
            && total > self.tail_budget
        {
            self.deferred_resize_target_width = Some(width);
            self.deferred_resize_warmed_from = total;
            return true;
        }
        self.cancel_deferred_resize();
        false
    }

    pub fn cancel_deferred_resize(&mut self) {
        self.deferred_resize_target_width = None;
        self.deferred_resize_warmed_from = 0;
    }

    /// Immediately expose all deferred children (for example, when the user opens
    /// transcript search or scrolls to the top of the published tail).
    pub fn publish_all(&mut self) -> bool {
        self.cancel_deferred_resize();
        if self.published_from == 0 && self.warmed_from == 0 {
            return false;
        }
        self.published_from = 0;
        self.warmed_from = 0;
        (self.request_render)();
        true
    }

    fn render_range(&mut self, from: usize, to: usize, width: usize) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        for index in from..to {
            let Some(child) = self.children.children.get(index) else {
                continue;
            };
            lines.extend(child.borrow_mut().render(width));
        }
        lines
    }

    fn visible_bounds(&mut self, total: usize) -> (usize, usize) {
        if self.published_from == 0 || total == 0 {
            self.published_from = 0;
            self.warmed_from = 0;
            return (0, total);
        }
        let first_visible = total.saturating_sub(self.tail_budget);
        if first_visible == 0 {
            self.published_from = 0;
            self.warmed_from = 0;
            return (0, total);
        }
        if self.published_from == PENDING_FIRST_PAINT {
            self.published_from = first_visible;
            self.warmed_from = first_visible;
        } else {
            self.published_from = self.published_from.min(first_visible);
            self.warmed_from = self.warmed_from.min(self.published_from);
        }
        (self.published_from, total)
    }

    fn render_frame(&mut self, width: usize) -> Vec<String> {
        let total = self.children.children.len();
        let width_changed = self.last_render_width.is_some_and(|prev| prev != width);
        if width_changed && !self.rearm_on_resize_suppressed && total > self.tail_budget {
            // PERF-DIVERGENCE(senpi progressive-transcript-container.ts): upstream only hydrates
            // progressively on initial load/clear, so resizing a settled transcript synchronously
            // re-wraps every offscreen child in one frame. Re-arming on width change lays out only
            // the visible tail on the resize frame and warms offscreen children at the new width
            // in bounded chunks before publishing the full transcript once.
            self.rearm();
        }
        self.last_render_width = Some(width);
        let (from, to) = self.visible_bounds(total);
        // Full range keeps `Container::render` (panic containment and the render-error log).
        // Every paint calls child `render`: in-place tool, bash, and animation updates have no
        // container invalidation, so a line cache keyed on the child set would be stale.
        if from == 0 && to == total {
            self.children.render(width)
        } else {
            self.render_range(from, to, width)
        }
    }
}

impl Component for ProgressiveTranscriptContainer {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.in_render = true;
        let lines = self.render_frame(width);
        self.in_render = false;
        lines
    }

    fn invalidate(&mut self) {
        self.children.invalidate();
    }

    fn dispose(&mut self) {
        self.hydration_halted = true;
        self.cancel_deferred_resize();
        self.children.dispose();
    }
}

impl ProgressiveTranscriptContainer {
    /// One bounded hydration step. Warms the next deferred chunk into each child's own width
    /// cache while keeping `published_from` fixed until `warmed_from` reaches `0`.
    pub fn warm_next_chunk(&mut self) {
        let _ = self.warm_next_chunk_limited(self.warm_chunk_size);
    }

    /// Advance hydration or deferred resize warming by at most `limit` children. `render` sets
    /// `in_render`, so a warm that re-enters the paint call does not widen the frame it is
    /// already painting. Returns `true` when the active warm phase just completed.
    pub(crate) fn warm_next_chunk_limited(&mut self, limit: usize) -> bool {
        if self.in_render || self.hydration_halted || limit == 0 || self.warm_chunk_size == 0 {
            return false;
        }
        if let Some(target_width) = self.deferred_resize_target_width {
            let total = self.children.children.len();
            let chunk_end = self.deferred_resize_warmed_from.min(total);
            if chunk_end == 0 {
                self.cancel_deferred_resize();
                return false;
            }
            let step = self.warm_chunk_size.min(limit);
            let chunk_start = chunk_end.saturating_sub(step);
            for index in chunk_start..chunk_end {
                if let Some(child) = self.children.children.get(index) {
                    let _ = child.borrow_mut().render(target_width);
                }
            }
            self.deferred_resize_warmed_from = chunk_start;
            if chunk_start == 0 {
                self.deferred_resize_target_width = None;
                (self.request_render)();
                return true;
            }
            return false;
        }
        if self.warmed_from == 0 || self.warmed_from == PENDING_FIRST_PAINT {
            return false;
        }
        let Some(width) = self.last_render_width else {
            return false;
        };
        let total = self.children.children.len();
        let chunk_end = self.warmed_from.min(total);
        let step = self.warm_chunk_size.min(limit);
        let chunk_start = chunk_end.saturating_sub(step);
        // PERF-DIVERGENCE(senpi progressive-transcript-container.ts): upstream lowers the exposed
        // watermark on every warm tick, which prepends rows above the viewport and triggers
        // O(N^2) scrollback replays in regular mode and redundant full-document clones in
        // fullscreen mode. Warming children into their width caches while keeping `published_from`
        // fixed until `warmed_from == 0` publishes the full transcript once.
        for index in chunk_start..chunk_end {
            if let Some(child) = self.children.children.get(index) {
                let _ = child.borrow_mut().render(width);
            }
        }
        self.warmed_from = chunk_start;
        if chunk_start == 0 {
            self.published_from = 0;
            (self.request_render)();
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::Instant;

    use maho_tui::tui::{Component, Container};

    use super::{
        PENDING_FIRST_PAINT, ProgressiveTranscriptContainer, ProgressiveTranscriptOptions,
    };

    struct LiveProbe {
        text: Rc<Cell<&'static str>>,
    }

    impl Component for LiveProbe {
        fn render(&mut self, _width: usize) -> Vec<String> {
            vec![self.text.get().to_owned()]
        }

        fn invalidate(&mut self) {}
    }

    struct WidthCachedRow {
        id: usize,
        cached_width: Option<usize>,
        cached_lines: Vec<String>,
        layout_calls: Rc<Cell<usize>>,
    }

    impl WidthCachedRow {
        fn new(id: usize, layout_calls: Rc<Cell<usize>>) -> Self {
            Self {
                id,
                cached_width: None,
                cached_lines: Vec::new(),
                layout_calls,
            }
        }
    }

    impl Component for WidthCachedRow {
        fn render(&mut self, width: usize) -> Vec<String> {
            if self.cached_width == Some(width) {
                return self.cached_lines.clone();
            }
            self.layout_calls.set(self.layout_calls.get() + 1);
            let lines = vec![format!("turn-{:04}-w{width}", self.id)];
            self.cached_width = Some(width);
            self.cached_lines = lines.clone();
            lines
        }

        fn invalidate(&mut self) {
            self.cached_width = None;
            self.cached_lines.clear();
        }
    }

    /// Legacy progressive container kept in tests to benchmark before vs. after in one run.
    struct LegacyProgressiveTranscriptContainer {
        children: Container,
        tail_budget: usize,
        warm_chunk_size: usize,
        hydrated_from: usize,
    }

    impl LegacyProgressiveTranscriptContainer {
        fn new(tail_budget: usize, warm_chunk_size: usize) -> Self {
            Self {
                children: Container::new(),
                tail_budget,
                warm_chunk_size,
                hydrated_from: PENDING_FIRST_PAINT,
            }
        }

        fn add_child(&mut self, component: Rc<RefCell<dyn Component>>) {
            self.children.add_child(component);
        }

        fn is_fully_hydrated(&self) -> bool {
            self.hydrated_from == 0
        }

        fn render(&mut self, width: usize) -> Vec<String> {
            let total = self.children.children.len();
            let first_visible = total.saturating_sub(self.tail_budget);
            let from = if self.hydrated_from == 0 || first_visible == 0 {
                self.hydrated_from = 0;
                0
            } else {
                self.hydrated_from = if self.hydrated_from == PENDING_FIRST_PAINT {
                    first_visible
                } else {
                    self.hydrated_from.min(first_visible)
                };
                self.hydrated_from
            };
            let mut lines = Vec::new();
            for index in from..total {
                if let Some(child) = self.children.children.get(index) {
                    lines.extend(child.borrow_mut().render(width));
                }
            }
            lines
        }

        fn warm_next_chunk_limited(&mut self, limit: usize) {
            if self.hydrated_from == 0 || limit == 0 {
                return;
            }
            let step = self.warm_chunk_size.min(limit);
            self.hydrated_from = self.hydrated_from.saturating_sub(step);
        }
    }

    fn container(tail_budget: usize, warm_chunk_size: usize) -> ProgressiveTranscriptContainer {
        ProgressiveTranscriptContainer::new(ProgressiveTranscriptOptions {
            tail_budget,
            warm_chunk_size,
            request_render: Rc::new(|| {}),
        })
    }

    /// Tool cards and Other children (bash output, animations) change text without a new child
    /// set and without `invalidate`. A second paint must show that text.
    #[test]
    fn second_render_shows_in_place_child_text_change() {
        let text = Rc::new(Cell::new("before"));
        let mut transcript = container(60, 100);
        transcript.add_child(Rc::new(RefCell::new(LiveProbe {
            text: Rc::clone(&text),
        })));
        assert_eq!(transcript.render(48), vec!["before".to_owned()]);
        text.set("after");
        assert_eq!(transcript.render(48), vec!["after".to_owned()]);
    }

    #[test]
    fn warming_keeps_published_tail_until_complete_then_publishes_full_transcript() {
        let render_requests = Rc::new(Cell::new(0usize));
        let requests_cb = Rc::clone(&render_requests);
        let mut transcript = ProgressiveTranscriptContainer::new(ProgressiveTranscriptOptions {
            tail_budget: 10,
            warm_chunk_size: 100,
            request_render: Rc::new(move || requests_cb.set(requests_cb.get() + 1)),
        });
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..34 {
            transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }

        let first = transcript.render(80);
        assert_eq!(first.len(), 10);
        assert_eq!(first[0], "turn-0024-w80");
        assert_eq!(layout_calls.get(), 10);
        assert!(!transcript.is_fully_hydrated());

        // First two warm ticks warm 8 children each into their caches without widening `render`.
        transcript.warm_next_chunk_limited(8);
        assert_eq!(layout_calls.get(), 18);
        assert_eq!(render_requests.get(), 0);
        assert_eq!(transcript.render(80), first);

        transcript.warm_next_chunk_limited(8);
        assert_eq!(layout_calls.get(), 26);
        assert_eq!(render_requests.get(), 0);
        assert_eq!(transcript.render(80), first);

        // Final warm tick completes hydration and fires a single render request.
        transcript.warm_next_chunk_limited(8);
        assert_eq!(layout_calls.get(), 34);
        assert_eq!(render_requests.get(), 1);
        assert!(transcript.is_fully_hydrated());

        let settled = transcript.render(80);
        assert_eq!(settled.len(), 34);
        assert_eq!(settled[0], "turn-0000-w80");
        assert_eq!(settled[33], "turn-0033-w80");
        // Final publish reused all warmed caches.
        assert_eq!(layout_calls.get(), 34);
    }

    #[test]
    fn appending_children_during_hydration_renders_new_tail_without_widening_head() {
        let mut transcript = container(10, 100);
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..30 {
            transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }

        let first = transcript.render(80);
        assert_eq!(first.len(), 10);
        assert_eq!(first[0], "turn-0020-w80");

        transcript.warm_next_chunk_limited(8);
        // Simulate user message + streaming assistant message appended while hydrating.
        transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
            30,
            Rc::clone(&layout_calls),
        ))));
        transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
            31,
            Rc::clone(&layout_calls),
        ))));

        let during = transcript.render(80);
        assert_eq!(during.len(), 12);
        assert_eq!(during[0], "turn-0020-w80");
        assert_eq!(during[11], "turn-0031-w80");

        while !transcript.is_fully_hydrated() {
            transcript.warm_next_chunk_limited(8);
        }
        let settled = transcript.render(80);
        assert_eq!(settled.len(), 32);
        assert_eq!(settled[0], "turn-0000-w80");
        assert_eq!(settled[31], "turn-0031-w80");
    }

    #[test]
    fn resize_rearms_and_cancels_stale_warming() {
        let mut transcript = container(10, 100);
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..40 {
            transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }

        let _ = transcript.render(120);
        while !transcript.is_fully_hydrated() {
            transcript.warm_next_chunk_limited(8);
        }
        assert_eq!(transcript.render(120).len(), 40);
        let before_resize = layout_calls.get();

        // First resize lays out only the tail (10 children) instead of all 40.
        let resized_100 = transcript.render(100);
        assert_eq!(resized_100.len(), 10);
        assert_eq!(resized_100[0], "turn-0030-w100");
        assert_eq!(layout_calls.get() - before_resize, 10);
        assert!(!transcript.is_fully_hydrated());

        // Partial warm at width 100, then another quick resize to 90 cancels width-100 warming.
        transcript.warm_next_chunk_limited(8);
        let before_second_resize = layout_calls.get();
        let resized_90 = transcript.render(90);
        assert_eq!(resized_90.len(), 10);
        assert_eq!(resized_90[0], "turn-0030-w90");
        assert_eq!(layout_calls.get() - before_second_resize, 10);

        while !transcript.is_fully_hydrated() {
            transcript.warm_next_chunk_limited(8);
        }
        let settled = transcript.render(90);
        assert_eq!(settled.len(), 40);
        assert_eq!(settled[0], "turn-0000-w90");
        assert_eq!(settled[39], "turn-0039-w90");
    }

    #[test]
    fn resize_does_not_rearm_when_suppressed() {
        let mut transcript = container(10, 100);
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..40 {
            transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }

        let _ = transcript.render(120);
        while !transcript.is_fully_hydrated() {
            transcript.warm_next_chunk_limited(8);
        }
        assert_eq!(transcript.render(120).len(), 40);

        transcript.set_rearm_on_resize_suppressed(true);
        let resized = transcript.render(100);
        assert_eq!(resized.len(), 40);
        assert!(transcript.is_fully_hydrated());
    }

    #[test]
    fn publish_all_immediately_exposes_deferred_history() {
        let mut transcript = container(10, 100);
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..40 {
            transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }

        assert_eq!(transcript.render(80).len(), 10);
        assert!(!transcript.is_fully_hydrated());
        assert!(transcript.can_warm());
        assert!(transcript.publish_all());
        assert!(transcript.is_fully_hydrated());
        assert!(!transcript.can_warm());
        assert_eq!(transcript.render(80).len(), 40);
    }

    #[test]
    fn deferred_resize_warms_retargets_and_cancels_on_return_to_displayed_width() {
        let mut transcript = container(10, 100);
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..40 {
            transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }

        let _ = transcript.render(120);
        while transcript.can_warm() {
            let _ = transcript.warm_next_chunk_limited(8);
        }
        assert!(transcript.is_fully_hydrated());
        assert!(!transcript.can_warm());

        // Start deferred resize to 100, warm 1 chunk, then retarget to 90.
        assert!(transcript.prepare_deferred_resize(100));
        assert!(transcript.is_deferred_resize_warming());
        assert!(transcript.can_warm());
        assert!(!transcript.warm_next_chunk_limited(8));

        assert!(transcript.prepare_deferred_resize(90));
        assert!(!transcript.warm_next_chunk_limited(8));

        // Returning to the already-displayed width (120) cancels warming immediately.
        assert!(!transcript.prepare_deferred_resize(120));
        assert!(!transcript.is_deferred_resize_warming());
        assert!(!transcript.can_warm());

        // Starting a real deferred resize to 80 warms all 40 children and completes once.
        assert!(transcript.prepare_deferred_resize(80));
        let mut completions = 0usize;
        while transcript.can_warm() {
            if transcript.warm_next_chunk_limited(8) {
                completions += 1;
            }
        }
        assert_eq!(completions, 1);
        assert!(!transcript.is_deferred_resize_warming());
        assert!(!transcript.can_warm());

        // Final render at 80 reuses all 40 warmed caches with 0 extra layout calls.
        transcript.set_rearm_on_resize_suppressed(true);
        let before_final = layout_calls.get();
        let settled = transcript.render(80);
        assert_eq!(settled.len(), 40);
        assert_eq!(settled[0], "turn-0000-w80");
        assert_eq!(settled[39], "turn-0039-w80");
        assert_eq!(layout_calls.get(), before_final);
        assert!(!transcript.can_warm());
    }

    #[test]
    fn can_warm_is_false_when_no_progress_possible() {
        let mut zero_chunk = container(10, 0);
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..30 {
            zero_chunk.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }
        let _ = zero_chunk.render(80);
        assert!(!zero_chunk.can_warm());

        let mut halted = container(10, 100);
        for id in 0..30 {
            halted.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }
        let _ = halted.render(80);
        assert!(halted.can_warm());
        halted.dispose();
        assert!(!halted.can_warm());
    }

    #[test]
    fn benchmark_hydration_and_resize_before_after() {
        const TOTAL: usize = 2_000;
        const TAIL: usize = 60;
        const CAP: usize = 8;

        // Legacy: exposes widened slice on every warm tick and relayouts all 2,000 on resize.
        let legacy_layouts = Rc::new(Cell::new(0usize));
        let mut legacy = LegacyProgressiveTranscriptContainer::new(TAIL, 100);
        for id in 0..TOTAL {
            legacy.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&legacy_layouts),
            ))));
        }
        let legacy_start = Instant::now();
        let mut legacy_prev = legacy.render(120);
        let mut legacy_frame_changes = 1usize;
        let mut legacy_emitted_lines = legacy_prev.len();
        while !legacy.is_fully_hydrated() {
            legacy.warm_next_chunk_limited(CAP);
            let next = legacy.render(120);
            if next != legacy_prev {
                legacy_frame_changes += 1;
                legacy_emitted_lines += next.len();
                legacy_prev = next;
            }
        }
        let legacy_hydrate_elapsed = legacy_start.elapsed();
        let legacy_resize_before = legacy_layouts.get();
        let legacy_resize_start = Instant::now();
        let legacy_resized = legacy.render(100);
        let legacy_resize_elapsed = legacy_resize_start.elapsed();
        let legacy_resize_layouts = legacy_layouts.get() - legacy_resize_before;

        // New: warms silently and publishes once; resize re-arms to tail only.
        let new_layouts = Rc::new(Cell::new(0usize));
        let mut modern = container(TAIL, 100);
        for id in 0..TOTAL {
            modern.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&new_layouts),
            ))));
        }
        let modern_start = Instant::now();
        let mut modern_prev = modern.render(120);
        let mut modern_frame_changes = 1usize;
        let mut modern_emitted_lines = modern_prev.len();
        while !modern.is_fully_hydrated() {
            modern.warm_next_chunk_limited(CAP);
            if modern.is_fully_hydrated() {
                let next = modern.render(120);
                if next != modern_prev {
                    modern_frame_changes += 1;
                    modern_emitted_lines += next.len();
                    modern_prev = next;
                }
            }
        }
        let modern_hydrate_elapsed = modern_start.elapsed();
        assert_eq!(modern_prev, legacy_prev);

        let modern_resize_before = new_layouts.get();
        let modern_resize_start = Instant::now();
        let _modern_resize_tail = modern.render(100);
        let modern_resize_elapsed = modern_resize_start.elapsed();
        let modern_resize_layouts = new_layouts.get() - modern_resize_before;

        while !modern.is_fully_hydrated() {
            modern.warm_next_chunk_limited(CAP);
        }
        let modern_resized = modern.render(100);
        assert_eq!(modern_resized, legacy_resized);

        assert_eq!(modern_frame_changes, 2);
        assert!(legacy_frame_changes > 200);
        assert!(modern_emitted_lines * 50 < legacy_emitted_lines);
        assert_eq!(modern_resize_layouts, TAIL);
        assert_eq!(legacy_resize_layouts, TOTAL);
        eprintln!(
            "progressive_transcript_bench: hydrate_old={legacy_hydrate_elapsed:?} (frames={legacy_frame_changes}, lines={legacy_emitted_lines}) hydrate_new={modern_hydrate_elapsed:?} (frames={modern_frame_changes}, lines={modern_emitted_lines}) resize_old={legacy_resize_elapsed:?} (layouts={legacy_resize_layouts}) resize_new={modern_resize_elapsed:?} (layouts={modern_resize_layouts})"
        );
    }
}
