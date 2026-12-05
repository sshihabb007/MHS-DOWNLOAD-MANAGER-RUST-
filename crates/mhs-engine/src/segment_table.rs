use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use mhs_core::models::SegmentChunk;

/// Sentinel `end` value indicating an open-ended segment (`end_byte == -1` in persisted schema).
pub const OPEN_END: u64 = u64::MAX;

/// Minimum total size (`256 KiB`) required before splitting across multiple HTTP segments.
pub const MIN_MULTI_SEGMENT_BYTES: u64 = 262_144;

/// Minimum remaining bytes (`512 KiB`) required on a victim segment before CAS work-stealing bisection.
pub const MIN_STEAL_REMAINING_BYTES: u64 = 524_288;

/// Minimum byte margin (`128 KiB`) left for the donor worker past its current cursor on a split.
pub const DONOR_FLOOR_BYTES: u64 = 131_072;

/// OS page alignment (`4 KiB`) enforced on initial partitions and dynamic bisection midpoints.
pub const PAGE_ALIGNMENT_BYTES: u64 = 4096;

/// Default maximum connection cap (`32`).
pub const DEFAULT_MAX_CONNECTIONS: usize = 32;

/// Unlocked maximum connection cap (`128`) when `allow_more_than_32_connections` is enabled.
pub const UNLOCKED_MAX_CONNECTIONS: usize = 128;

/// Default maximum dynamic segment slots (`64`).
pub const DEFAULT_MAX_DYNAMIC_SEGMENTS: usize = 64;

/// Unlocked maximum dynamic segment slots (`256`).
pub const UNLOCKED_MAX_DYNAMIC_SEGMENTS: usize = 256;

/// Slot lifecycle states stored in [`AtomicSegmentSlot::state`].
pub const SLOT_FREE: u8 = 0;
pub const SLOT_RESERVED: u8 = 1;
pub const SLOT_PENDING: u8 = 2;
pub const SLOT_ACTIVE: u8 = 3;
pub const SLOT_COMPLETED: u8 = 4;
pub const SLOT_ERROR: u8 = 5;
pub const SLOT_CANCELLED: u8 = 6;
pub const SLOT_STEALING: u8 = 7;

/// Cache-line padded (`#[repr(align(64))]`) lock-free segment descriptor.
///
/// Adjacent slots sit on distinct 64-byte CPU cache lines to prevent false sharing
/// across concurrent segment workers.
#[repr(align(64))]
#[derive(Debug)]
pub struct AtomicSegmentSlot {
    pub start: AtomicU64,
    pub end: AtomicU64,
    pub downloaded: AtomicU64,
    pub claimed: AtomicU64,
    pub last_rate_bps: AtomicU64,
    pub slow_since_ms: AtomicU64,
    pub started_ms: AtomicU64,
    pub state: AtomicU8,
    pub first_byte_received: AtomicBool,
    pub active_worker: AtomicBool,
    pub preempted: AtomicBool,
    pub segment_index: AtomicU32,
}

const _: () = {
    assert!(std::mem::align_of::<AtomicSegmentSlot>() == 64);
    assert!(std::mem::size_of::<AtomicSegmentSlot>() == 64);
};

impl AtomicSegmentSlot {
    /// Creates an unallocated (`SLOT_FREE`) cache-line padded slot.
    pub fn new_free() -> Self {
        Self {
            start: AtomicU64::new(0),
            end: AtomicU64::new(OPEN_END),
            downloaded: AtomicU64::new(0),
            claimed: AtomicU64::new(0),
            last_rate_bps: AtomicU64::new(0),
            slow_since_ms: AtomicU64::new(0),
            started_ms: AtomicU64::new(0),
            state: AtomicU8::new(SLOT_FREE),
            first_byte_received: AtomicBool::new(false),
            active_worker: AtomicBool::new(false),
            preempted: AtomicBool::new(false),
            segment_index: AtomicU32::new(0),
        }
    }

    /// Returns `true` when this slot represents an open-ended transfer (`end == OPEN_END`).
    pub fn is_open_ended(&self) -> bool {
        self.end.load(Ordering::Acquire) == OPEN_END
    }

    /// Returns inclusive span (`end - start + 1`) or `None` when open-ended.
    pub fn total_span(&self) -> Option<u64> {
        let end = self.end.load(Ordering::Acquire);
        if end == OPEN_END {
            return None;
        }
        let start = self.start.load(Ordering::Relaxed);
        Some(end.saturating_sub(start).saturating_add(1))
    }

    /// Returns remaining durable bytes in this segment, or `None` when open-ended.
    pub fn remaining_bytes(&self) -> Option<u64> {
        let span = self.total_span()?;
        let dl = self.downloaded.load(Ordering::Acquire);
        Some(span.saturating_sub(dl))
    }

    /// Returns remaining bytes accounting for any in-flight disk writes (`claimed`).
    pub fn remaining_unclaimed_bytes(&self) -> Option<u64> {
        let span = self.total_span()?;
        let dl = self.downloaded.load(Ordering::Acquire);
        let cl = self.claimed.load(Ordering::Acquire);
        Some(span.saturating_sub(dl.max(cl)))
    }

    /// Returns current durable byte offset (`start + downloaded`).
    pub fn cursor(&self) -> u64 {
        self.start
            .load(Ordering::Relaxed)
            .saturating_add(self.downloaded.load(Ordering::Acquire))
    }

    /// Returns current byte offset including any in-flight disk writes (`start + max(downloaded, claimed)`).
    pub fn claimed_cursor(&self) -> u64 {
        let dl = self.downloaded.load(Ordering::Acquire);
        let cl = self.claimed.load(Ordering::Acquire);
        self.start
            .load(Ordering::Relaxed)
            .saturating_add(dl.max(cl))
    }

    fn init_bounds(&self, index: u32, start: u64, end: u64, downloaded: u64, state: u8) {
        self.start.store(start, Ordering::Relaxed);
        self.end.store(end, Ordering::Relaxed);
        self.downloaded.store(downloaded, Ordering::Relaxed);
        self.claimed.store(downloaded, Ordering::Relaxed);
        self.last_rate_bps.store(0, Ordering::Relaxed);
        self.slow_since_ms.store(0, Ordering::Relaxed);
        self.started_ms.store(0, Ordering::Relaxed);
        self.first_byte_received.store(false, Ordering::Relaxed);
        self.active_worker.store(false, Ordering::Relaxed);
        self.preempted.store(false, Ordering::Relaxed);
        self.segment_index.store(index, Ordering::Relaxed);
        self.state.store(state, Ordering::Release);
    }

    fn state_label(&self) -> &'static str {
        match self.state.load(Ordering::Acquire) {
            SLOT_COMPLETED => "Completed.",
            SLOT_ACTIVE | SLOT_STEALING => "Receiving data...",
            SLOT_PENDING => "Paused",
            SLOT_CANCELLED => "Disconnect.",
            SLOT_ERROR => "Error",
            _ => "",
        }
    }
}

/// Lock-free fixed-capacity segment table supporting initial 4 KiB-aligned partitioning,
/// v1.2.4 persisted segment restoration, and atomic CAS work-stealing bisection.
#[derive(Debug)]
pub struct SegmentTable {
    slots: Box<[AtomicSegmentSlot]>,
    high_water_len: AtomicUsize,
    next_segment_id: AtomicU32,
    max_segments: usize,
}

impl SegmentTable {
    /// Creates a new [`SegmentTable`] partitioned across up to `max_connections` workers.
    pub fn new(
        total_bytes: Option<u64>,
        max_connections: usize,
        max_segments: usize,
        resume_supported: bool,
    ) -> Self {
        let cap = max_segments.clamp(1, UNLOCKED_MAX_DYNAMIC_SEGMENTS);
        let mut slots_vec = Vec::with_capacity(cap);
        for _ in 0..cap {
            slots_vec.push(AtomicSegmentSlot::new_free());
        }

        if total_bytes == Some(0) {
            slots_vec[0].init_bounds(1, 0, OPEN_END, 0, SLOT_COMPLETED);
            return Self {
                slots: slots_vec.into_boxed_slice(),
                high_water_len: AtomicUsize::new(1),
                next_segment_id: AtomicU32::new(2),
                max_segments: cap,
            };
        }

        let desired_conns = match total_bytes {
            Some(total) if resume_supported && total >= MIN_MULTI_SEGMENT_BYTES => {
                max_connections.clamp(1, cap)
            }
            _ => 1,
        };

        if desired_conns == 1 {
            let end = total_bytes.map(|t| t - 1).unwrap_or(OPEN_END);
            slots_vec[0].init_bounds(1, 0, end, 0, SLOT_PENDING);
            return Self {
                slots: slots_vec.into_boxed_slice(),
                high_water_len: AtomicUsize::new(1),
                next_segment_id: AtomicU32::new(2),
                max_segments: cap,
            };
        }

        let total = total_bytes.expect("total_bytes is Some when desired_conns > 1");
        let mut base_span = ((total / desired_conns as u64) + (PAGE_ALIGNMENT_BYTES - 1))
            & !(PAGE_ALIGNMENT_BYTES - 1);
        if base_span == 0 || base_span.saturating_mul((desired_conns - 1) as u64) >= total {
            base_span = (total / desired_conns as u64).max(1);
        }

        let mut cursor = 0u64;
        let mut count = 0usize;
        for idx in 0..desired_conns {
            if cursor >= total {
                break;
            }
            let end = if idx + 1 == desired_conns {
                total - 1
            } else {
                (cursor.saturating_add(base_span).saturating_sub(1)).min(total - 1)
            };
            slots_vec[count].init_bounds((count + 1) as u32, cursor, end, 0, SLOT_PENDING);
            count += 1;
            cursor = end.saturating_add(1);
        }

        Self {
            slots: slots_vec.into_boxed_slice(),
            high_water_len: AtomicUsize::new(count),
            next_segment_id: AtomicU32::new((count + 1) as u32),
            max_segments: cap,
        }
    }

    /// Restores persisted [`SegmentChunk`] entries (e.g. from `v1.2.4` `mehedi_downloads.json`),
    /// clamping each segment's downloaded byte count to `[0, min(span, disk_len - start)]`.
    pub fn from_persisted_segments(
        segments: &[SegmentChunk],
        disk_len: u64,
        total_bytes: Option<u64>,
        max_connections: usize,
        max_segments: usize,
        resume_supported: bool,
    ) -> Self {
        if total_bytes == Some(0)
            || segments.is_empty()
            || (!resume_supported && segments.len() > 1)
        {
            return Self::new(total_bytes, max_connections, max_segments, resume_supported);
        }

        struct ParsedSeg {
            raw_index: i32,
            start: u64,
            end: u64,
            downloaded_bytes: i64,
        }

        let mut parsed = Vec::with_capacity(segments.len());
        for seg in segments {
            if seg.start_byte < 0 {
                return Self::new(total_bytes, max_connections, max_segments, resume_supported);
            }
            let start = seg.start_byte as u64;
            let end = if seg.end_byte < 0 {
                if segments.len() > 1 || total_bytes.is_some() {
                    return Self::new(total_bytes, max_connections, max_segments, resume_supported);
                }
                OPEN_END
            } else {
                let e = seg.end_byte as u64;
                if e < start {
                    return Self::new(total_bytes, max_connections, max_segments, resume_supported);
                }
                e
            };
            parsed.push(ParsedSeg {
                raw_index: seg.segment_index,
                start,
                end,
                downloaded_bytes: seg.downloaded_bytes,
            });
        }

        parsed.sort_by_key(|s| (s.start, s.end));

        if parsed[0].start != 0 || parsed[0].end == OPEN_END {
            return Self::new(total_bytes, max_connections, max_segments, resume_supported);
        }
        for i in 1..parsed.len() {
            if parsed[i - 1].end.checked_add(1) != Some(parsed[i].start) {
                return Self::new(total_bytes, max_connections, max_segments, resume_supported);
            }
        }
        if let Some(total) = total_bytes
            && parsed.last().unwrap().end.checked_add(1) != Some(total)
        {
            return Self::new(total_bytes, max_connections, max_segments, resume_supported);
        }

        let cap = max_segments
            .max(parsed.len())
            .clamp(1, UNLOCKED_MAX_DYNAMIC_SEGMENTS.max(parsed.len()));
        let mut slots_vec = Vec::with_capacity(cap);
        for _ in 0..cap {
            slots_vec.push(AtomicSegmentSlot::new_free());
        }

        let needs_rebase = parsed.iter().any(|p| p.raw_index <= 0);
        let mut max_id = 0u32;
        for (slot_idx, ps) in parsed.iter().enumerate() {
            let max_span = ps.end - ps.start + 1;
            let max_avail = disk_len.saturating_sub(ps.start);
            let dl = if resume_supported {
                u64::try_from(ps.downloaded_bytes)
                    .unwrap_or(0)
                    .min(max_span)
                    .min(max_avail)
            } else {
                0
            };
            let state = if dl >= max_span {
                SLOT_COMPLETED
            } else {
                SLOT_PENDING
            };
            let seg_index = if needs_rebase {
                (slot_idx + 1) as u32
            } else {
                u32::try_from(ps.raw_index).unwrap_or((slot_idx + 1) as u32)
            };
            max_id = max_id.max(seg_index);
            slots_vec[slot_idx].init_bounds(seg_index, ps.start, ps.end, dl, state);
        }

        Self {
            slots: slots_vec.into_boxed_slice(),
            high_water_len: AtomicUsize::new(parsed.len()),
            next_segment_id: AtomicU32::new(
                max_id.saturating_add(1).max((parsed.len() + 1) as u32),
            ),
            max_segments: cap,
        }
    }

    /// Returns a reference to slot `idx` if allocated within capacity.
    pub fn slot(&self, idx: usize) -> Option<&AtomicSegmentSlot> {
        self.slots.get(idx)
    }

    /// Returns the total pre-allocated slot capacity.
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Returns the maximum dynamic segments configured for this table.
    pub fn max_segments(&self) -> usize {
        self.max_segments
    }

    /// Returns the current number of allocated segment slots (`high_water_len`).
    pub fn allocated_len(&self) -> usize {
        self.high_water_len.load(Ordering::Acquire)
    }

    /// Lock-free work-stealing bisection:
    ///
    /// Scans active slots for the largest remaining span `>= 524_288` bytes (512 KiB),
    /// computes a 4 KiB-aligned midpoint with `midpoint > cursor + 131_072` (128 KiB donor floor),
    /// atomically shrinks the victim via `victim.end.compare_exchange(old_end, midpoint - 1, AcqRel, Acquire)`,
    /// and allocates a new slot `[midpoint..old_end]`.
    pub fn try_steal_half(&self, max_segments: usize) -> Option<usize> {
        let cap = max_segments.min(self.slots.len());
        if cap <= 1 {
            return None;
        }

        // Reserve a free destination slot first so concurrent thieves can never exceed `cap`.
        let mut reserved_idx = None;
        for idx in 0..cap {
            if self.slots[idx]
                .state
                .compare_exchange(
                    SLOT_FREE,
                    SLOT_RESERVED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                reserved_idx = Some(idx);
                break;
            }
        }
        let new_idx = reserved_idx?;

        for _attempt in 0..64 {
            let scan_limit = self.high_water_len.load(Ordering::Acquire).min(cap);
            let mut best: Option<(usize, u8, u64, u64, u64)> = None;

            for idx in 0..scan_limit {
                if idx == new_idx {
                    continue;
                }
                let cand = &self.slots[idx];
                let st = cand.state.load(Ordering::Acquire);
                if st != SLOT_ACTIVE && st != SLOT_PENDING {
                    continue;
                }
                let old_end = cand.end.load(Ordering::Acquire);
                if old_end == OPEN_END {
                    continue;
                }
                let start = cand.start.load(Ordering::Relaxed);
                let dl = cand.downloaded.load(Ordering::Acquire);
                let cl = cand.claimed.load(Ordering::SeqCst);
                let cursor = start.saturating_add(dl.max(cl));
                if old_end < cursor {
                    continue;
                }
                let rem = old_end - cursor + 1;
                if rem < MIN_STEAL_REMAINING_BYTES {
                    continue;
                }
                let raw_mid = cursor.saturating_add(rem / 2);
                let midpoint = (raw_mid.saturating_add(PAGE_ALIGNMENT_BYTES - 1))
                    & !(PAGE_ALIGNMENT_BYTES - 1);
                if midpoint <= cursor.saturating_add(DONOR_FLOOR_BYTES) || midpoint > old_end {
                    continue;
                }
                if best.is_none_or(|(_, _, best_rem, _, _)| rem > best_rem) {
                    best = Some((idx, st, rem, old_end, midpoint));
                }
            }

            let Some((victim_idx, cur_st, _rem, old_end, midpoint)) = best else {
                self.slots[new_idx]
                    .state
                    .store(SLOT_FREE, Ordering::Release);
                return None;
            };

            let victim = &self.slots[victim_idx];
            if victim
                .state
                .compare_exchange(cur_st, SLOT_STEALING, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }

            if victim
                .end
                .compare_exchange(old_end, midpoint - 1, Ordering::SeqCst, Ordering::Acquire)
                .is_ok()
            {
                let start = victim.start.load(Ordering::Relaxed);
                let after_dl = victim.downloaded.load(Ordering::SeqCst);
                let after_cl = victim.claimed.load(Ordering::SeqCst);
                let after_cursor = start.saturating_add(after_dl.max(after_cl));
                if after_cursor > midpoint {
                    // Worker read `old_end` before CAS and already claimed bytes into `[midpoint..]`.
                    // Roll back `victim.end` before releasing `SLOT_STEALING` so zero overlap occurs.
                    victim.end.store(old_end, Ordering::SeqCst);
                    victim.state.store(cur_st, Ordering::Release);
                    continue;
                }

                let seg_id = self.next_segment_id.fetch_add(1, Ordering::Relaxed);
                let child = &self.slots[new_idx];
                child.init_bounds(seg_id, midpoint, old_end, 0, SLOT_ACTIVE);
                child.active_worker.store(true, Ordering::Release);
                self.high_water_len.fetch_max(new_idx + 1, Ordering::AcqRel);
                victim.state.store(cur_st, Ordering::Release);
                return Some(new_idx);
            }

            victim.state.store(cur_st, Ordering::Release);
        }

        self.slots[new_idx]
            .state
            .store(SLOT_FREE, Ordering::Release);
        None
    }

    /// Sums durable downloaded bytes across all initialized slots.
    pub fn total_downloaded(&self) -> u64 {
        let len = self
            .high_water_len
            .load(Ordering::Acquire)
            .min(self.slots.len());
        let mut sum = 0u64;
        for idx in 0..len {
            let st = self.slots[idx].state.load(Ordering::Acquire);
            if st != SLOT_FREE && st != SLOT_RESERVED {
                sum = sum.saturating_add(self.slots[idx].downloaded.load(Ordering::Acquire));
            }
        }
        sum
    }

    /// Returns `true` when all non-free slots are completed (`SLOT_COMPLETED` or 0 remaining bytes).
    pub fn all_completed(&self) -> bool {
        let len = self
            .high_water_len
            .load(Ordering::Acquire)
            .min(self.slots.len());
        let mut saw_any = false;
        for idx in 0..len {
            let slot = &self.slots[idx];
            let st = slot.state.load(Ordering::Acquire);
            if st == SLOT_FREE || st == SLOT_RESERVED || st == SLOT_CANCELLED {
                continue;
            }
            saw_any = true;
            if st == SLOT_ERROR {
                return false;
            }
            if let Some(rem) = slot.remaining_bytes() {
                if rem > 0 {
                    return false;
                }
            } else if st != SLOT_COMPLETED {
                return false;
            }
        }
        saw_any
    }

    /// Exports current slots sorted by `start` as persisted [`SegmentChunk`] entries.
    pub fn to_persisted_segments(&self, part_file_path: &str) -> Vec<SegmentChunk> {
        let len = self
            .high_water_len
            .load(Ordering::Acquire)
            .min(self.slots.len());
        let mut out = Vec::with_capacity(len);
        for idx in 0..len {
            let slot = &self.slots[idx];
            let st = slot.state.load(Ordering::Acquire);
            if st == SLOT_FREE || st == SLOT_RESERVED {
                continue;
            }
            let start = slot.start.load(Ordering::Relaxed);
            let end_raw = slot.end.load(Ordering::Acquire);
            let end_i64 = if end_raw == OPEN_END {
                -1
            } else {
                i64::try_from(end_raw).unwrap_or(i64::MAX)
            };
            let dl = slot.downloaded.load(Ordering::Acquire);
            out.push(SegmentChunk {
                segment_index: slot.segment_index.load(Ordering::Relaxed) as i32,
                start_byte: i64::try_from(start).unwrap_or(i64::MAX),
                end_byte: end_i64,
                downloaded_bytes: i64::try_from(dl).unwrap_or(i64::MAX),
                segment_state: slot.state_label().to_string(),
                part_file_path: part_file_path.to_string(),
                extra: Default::default(),
            });
        }
        out.sort_by_key(|s| s.start_byte);
        out
    }
}
