//! Dirty-rectangle clipping, merging, and static-frame detection for `zb-capture`.
//!
//! Operates strictly inline on `SmallVec<[DirtyRect; 8]>` with zero heap allocation
//! on the capture hot path.

use smallvec::SmallVec;
use zb_proto::DirtyRect;

/// Hard inline capacity matching `CapturedFrame::dirty_rects` (`SmallVec<[DirtyRect; 8]>`).
pub const MAX_TRACKED_DIRTY_RECTS: usize = 8;

/// Summary of dirty-rectangle activity for a single captured frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DirtyRectSummary {
    pub rect_count: usize,
    pub total_area: u64,
    pub coverage_ratio: f32,
    pub is_static: bool,
    pub is_full_frame: bool,
}

/// Clips and merges up to [`MAX_TRACKED_DIRTY_RECTS`] (8) dirty rectangles inline
/// without dynamic heap allocation.
///
/// Maintained invariants:
/// 1. `rects.len() <= MAX_TRACKED_DIRTY_RECTS` (never spills `SmallVec` to the heap).
/// 2. Every stored rect has strictly positive `width` and `height` clipped to
///    `[0, frame_width] x [0, frame_height]`.
/// 3. All stored rects are pairwise disjoint (non-overlapping and non-touching),
///    so summing their areas equals the exact covered area.
#[derive(Debug, Clone)]
pub struct DirtyRectTracker {
    frame_width: u32,
    frame_height: u32,
    rects: SmallVec<[DirtyRect; MAX_TRACKED_DIRTY_RECTS]>,
}

impl DirtyRectTracker {
    pub fn new(frame_width: u32, frame_height: u32) -> Self {
        Self {
            frame_width,
            frame_height,
            rects: SmallVec::new(),
        }
    }

    pub fn resize(&mut self, frame_width: u32, frame_height: u32) {
        self.frame_width = frame_width;
        self.frame_height = frame_height;
        self.rects.clear();
    }

    pub const fn frame_dimensions(&self) -> (u32, u32) {
        (self.frame_width, self.frame_height)
    }

    pub fn clear(&mut self) {
        self.rects.clear();
    }

    /// Clips a raw dirty rectangle against `[0, frame_width] x [0, frame_height]`.
    /// Returns `None` if the rectangle is empty or completely outside the frame.
    pub fn clip_rect(&self, rect: DirtyRect) -> Option<DirtyRect> {
        if rect.width <= 0 || rect.height <= 0 || self.frame_width == 0 || self.frame_height == 0 {
            return None;
        }

        let fw = i64::from(self.frame_width);
        let fh = i64::from(self.frame_height);

        let x0 = i64::from(rect.x).max(0);
        let y0 = i64::from(rect.y).max(0);
        let x1 = (i64::from(rect.x) + i64::from(rect.width)).min(fw);
        let y1 = (i64::from(rect.y) + i64::from(rect.height)).min(fh);

        if x1 <= x0 || y1 <= y0 {
            return None;
        }

        Some(DirtyRect {
            x: x0 as i32,
            y: y0 as i32,
            width: (x1 - x0) as i32,
            height: (y1 - y0) as i32,
        })
    }

    /// Replaces tracked rectangles with a clipped/merged set from `raw_rects`.
    pub fn ingest(&mut self, raw_rects: &[DirtyRect]) -> DirtyRectSummary {
        self.rects.clear();
        self.push_batch(raw_rects);
        self.summary()
    }

    /// Appends a batch of raw rectangles into the current frame tracker.
    pub fn push_batch(&mut self, raw_rects: &[DirtyRect]) {
        for &rect in raw_rects {
            self.push_rect(rect);
        }
    }

    /// Clips and merges a single rectangle into the inline set.
    /// Returns `true` if the rectangle contributed non-empty area inside the frame.
    pub fn push_rect(&mut self, rect: DirtyRect) -> bool {
        let Some(clipped) = self.clip_rect(rect) else {
            return false;
        };

        self.insert_merged(clipped);
        true
    }

    pub fn rects(&self) -> &SmallVec<[DirtyRect; MAX_TRACKED_DIRTY_RECTS]> {
        &self.rects
    }

    /// Moves the tracked inline rectangles out for attachment to `CapturedFrame`,
    /// resetting the tracker for the next frame without heap allocation.
    pub fn take_rects(&mut self) -> SmallVec<[DirtyRect; MAX_TRACKED_DIRTY_RECTS]> {
        let mut out = SmallVec::new();
        core::mem::swap(&mut self.rects, &mut out);
        out
    }

    /// Returns `true` when zero pixels inside the frame changed.
    pub fn is_static(&self) -> bool {
        self.rects.is_empty()
    }

    /// Exact total dirty pixel area across all tracked (pairwise-disjoint) rectangles.
    pub fn total_dirty_area(&self) -> u64 {
        let max_area = u64::from(self.frame_width) * u64::from(self.frame_height);
        let sum: u64 = self.rects.iter().copied().map(rect_area).sum();
        sum.min(max_area)
    }

    /// Fraction of the frame covered by dirty rectangles in `[0.0, 1.0]`.
    pub fn dirty_coverage_ratio(&self) -> f32 {
        let frame_area = u64::from(self.frame_width) * u64::from(self.frame_height);
        if frame_area == 0 || self.rects.is_empty() {
            return 0.0;
        }
        (self.total_dirty_area() as f64 / frame_area as f64).clamp(0.0, 1.0) as f32
    }

    pub fn summary(&self) -> DirtyRectSummary {
        let frame_area = u64::from(self.frame_width) * u64::from(self.frame_height);
        let total_area = self.total_dirty_area();
        let coverage_ratio = if frame_area == 0 || total_area == 0 {
            0.0
        } else {
            (total_area as f64 / frame_area as f64).clamp(0.0, 1.0) as f32
        };

        DirtyRectSummary {
            rect_count: self.rects.len(),
            total_area,
            coverage_ratio,
            is_static: self.rects.is_empty(),
            is_full_frame: frame_area > 0 && total_area >= frame_area,
        }
    }

    fn insert_merged(&mut self, mut candidate: DirtyRect) {
        // Step 1: Fixpoint merge against any overlapping or edge-touching rect.
        loop {
            let mut merged_any = false;
            let mut idx = 0;
            while idx < self.rects.len() {
                if rects_overlap_or_touch(self.rects[idx], candidate) {
                    let existing = self.rects.swap_remove(idx);
                    candidate = rect_union(existing, candidate);
                    merged_any = true;
                } else {
                    idx += 1;
                }
            }
            if !merged_any {
                break;
            }
        }

        // Step 2: If inline capacity permits, push directly (zero heap alloc).
        if self.rects.len() < MAX_TRACKED_DIRTY_RECTS {
            self.rects.push(candidate);
            return;
        }

        // Step 3: Capacity is full (8 disjoint rects + 1 new disjoint rect = 9).
        // Pick the pair with minimum bounding-box area overhead to merge, then
        // re-run fixpoint overlap merging on the resulting bounding box.
        let mut all = [DirtyRect::default(); MAX_TRACKED_DIRTY_RECTS + 1];
        for (slot, &r) in all.iter_mut().zip(self.rects.iter()) {
            *slot = r;
        }
        all[MAX_TRACKED_DIRTY_RECTS] = candidate;

        let mut best_i = 0usize;
        let mut best_j = 1usize;
        let mut best_waste = u64::MAX;
        let mut best_union_area = u64::MAX;

        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                let u = rect_union(all[i], all[j]);
                let u_area = rect_area(u);
                let waste = u_area.saturating_sub(rect_area(all[i]) + rect_area(all[j]));
                if waste < best_waste || (waste == best_waste && u_area < best_union_area) {
                    best_waste = waste;
                    best_union_area = u_area;
                    best_i = i;
                    best_j = j;
                }
            }
        }

        let merged = rect_union(all[best_i], all[best_j]);
        self.rects.clear();
        for (idx, &r) in all.iter().enumerate() {
            if idx != best_i && idx != best_j {
                self.rects.push(r);
            }
        }
        // `self.rects.len()` is now 7; recursively merge `merged` in case its
        // expanded bounding box now touches or overlaps another surviving rect.
        self.insert_merged(merged);
    }
}

#[inline]
pub fn rect_area(rect: DirtyRect) -> u64 {
    if rect.width <= 0 || rect.height <= 0 {
        return 0;
    }
    rect.width as u64 * rect.height as u64
}

#[inline]
fn rects_overlap_or_touch(a: DirtyRect, b: DirtyRect) -> bool {
    let ax0 = i64::from(a.x);
    let ay0 = i64::from(a.y);
    let ax1 = ax0 + i64::from(a.width);
    let ay1 = ay0 + i64::from(a.height);

    let bx0 = i64::from(b.x);
    let by0 = i64::from(b.y);
    let bx1 = bx0 + i64::from(b.width);
    let by1 = by0 + i64::from(b.height);

    // Overlap or share a contiguous edge (including exact corner adjacency when
    // sharing at least one interval; strictly avoid corner-only point touch).
    let x_overlap = ax0 < bx1 && bx0 < ax1;
    let y_overlap = ay0 < by1 && by0 < ay1;
    let x_touch = ax1 == bx0 || bx1 == ax0;
    let y_touch = ay1 == by0 || by1 == ay0;

    (x_overlap && y_overlap) || (x_touch && y_overlap) || (y_touch && x_overlap)
}

#[inline]
fn rect_union(a: DirtyRect, b: DirtyRect) -> DirtyRect {
    let x0 = i64::from(a.x).min(i64::from(b.x));
    let y0 = i64::from(a.y).min(i64::from(b.y));
    let x1 = (i64::from(a.x) + i64::from(a.width)).max(i64::from(b.x) + i64::from(b.width));
    let y1 = (i64::from(a.y) + i64::from(a.height)).max(i64::from(b.y) + i64::from(b.height));

    DirtyRect {
        x: x0 as i32,
        y: y0 as i32,
        width: (x1 - x0) as i32,
        height: (y1 - y0) as i32,
    }
}
