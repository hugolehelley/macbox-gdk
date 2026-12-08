//! Explicit-offset Metal placement heaps (`MTLHeapTypePlacement`) for aliased
//! render/UAV target pools.
//!
//! Titles commonly map many non-overlapping render/depth/UAV targets across a
//! large virtual reservation backed by a much smaller pool of shared 64 KiB
//! console physical pages (`XMemMapPhysicalPages`). Allocating an independent
//! Metal private texture per virtual address multiplies wired GPU memory by
//! 3x-4x on 24 GiB Macs.
//!
//! Here, when a physical-page reservation holds multiple target resources that
//! share console physical pages, we query each target's Metal `(size, align)`
//! and pack them largest-first into a single `MTLHeapTypePlacement` heap under
//! one strict invariant: **two targets may overlap in the Metal heap if and
//! only if they share at least one console physical page.** Because the title
//! already separates physically-aliased resources with layout-from-`UNDEFINED`
//! / aliasing barriers and clears, non-sharing targets never collide and
//! sharing targets reuse the same Metal backing memory safely.
//!
//! Controlled at runtime by `MACBOX_METAL_ALIAS_POOL` (default ON; set `0`,
//! `off`, or `false` to disable without rebuilding).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::resource::ResourceDesc;

use super::{Handle, TextureArgs};

const PAGE: usize = 64 << 10;

/// Callback installed by `gdk-hle` (`xmem`) reporting the 64 KiB physical
/// pages mapped in `[from, to)` in ascending virtual-address order.
/// Returns `false` (leaving `out` unused) if the physical table lock is busy.
pub type MappedPages = fn(from: usize, to: usize, out: &mut Vec<(usize, [usize; 2])>) -> bool;

static MAPPED_PAGES: OnceLock<MappedPages> = OnceLock::new();

/// Registers the `xmem` physical-page query callback once at startup.
pub(crate) fn register_mapped_pages(f: MappedPages) {
    let _ = MAPPED_PAGES.set(f);
}

/// Whether `MACBOX_METAL_ALIAS_POOL` is enabled (default ON).
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !std::env::var("MACBOX_METAL_ALIAS_POOL")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"))
    })
}

/// RAII owner of a Metal `MTLHeapTypePlacement` handle. Held by both the
/// active layout and every `MetalTexture` placed inside it so the heap stays
/// resident until the last texture placed in it is dropped and retired past
/// in-flight GPU work via [`super::memory::collect`].
pub(crate) struct PlacementHeap {
    handle: Handle,
    bytes: u64,
}

impl PlacementHeap {
    fn new(handle: Handle, bytes: u64) -> Self {
        super::texture::add_target_bytes(bytes);
        Self { handle, bytes }
    }

    #[inline]
    pub(crate) fn handle(&self) -> Handle {
        self.handle
    }
}

impl Drop for PlacementHeap {
    fn drop(&mut self) {
        super::texture::sub_target_bytes(self.bytes);
        super::memory::bury(self.handle);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct TexKey {
    kind: u64,
    format: u64,
    width: u64,
    height: u64,
    depth: u64,
    layers: u64,
    levels: u64,
    samples: u64,
    usage: u64,
    storage: u64,
}

impl TexKey {
    fn from_args(a: &TextureArgs) -> Self {
        Self {
            kind: a.kind,
            format: a.format,
            width: a.width,
            height: a.height,
            depth: a.depth,
            layers: a.layers,
            levels: a.levels,
            samples: a.samples,
            usage: a.usage,
            storage: a.storage,
        }
    }
}

struct Member {
    object: usize,
    end: usize,
    desc: ResourceDesc,
}

struct PlacedSlot {
    offset: u64,
    key: TexKey,
}

struct Layout {
    range: (usize, usize),
    generation: u64,
    heap: Arc<PlacementHeap>,
    places: HashMap<usize, PlacedSlot>,
}

#[derive(Default)]
struct State {
    /// Physical-page reservations: `start -> (end, generation)`.
    reservations: BTreeMap<usize, (usize, u64)>,
    /// Live target resources placed at virtual addresses: `address -> Member`.
    members: BTreeMap<usize, Member>,
    layouts: Vec<Layout>,
    /// Reservations already checked and found non-aliased or unplaceable for `generation`.
    skipped: Vec<(usize, usize, u64)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static NEXT_GEN: AtomicU64 = AtomicU64::new(1);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Records a direct-mapped Metal physical-page reservation `[base, base + len)`.
pub(crate) fn reserved(base: usize, len: usize) {
    if base == 0 || len == 0 {
        return;
    }
    let end = base.saturating_add(len);
    let generation = NEXT_GEN.fetch_add(1, Ordering::Relaxed);
    let mut g = state();
    let s = g.get_or_insert_with(State::default);
    s.reservations.insert(base, (end, generation));
    s.layouts.retain(|l| l.range.0 != base);
    s.skipped.retain(|r| r.0 != base);
}

/// Removes a physical-page reservation starting at `base`.
pub(crate) fn released(base: usize) {
    if base == 0 {
        return;
    }
    let mut g = state();
    let Some(s) = g.as_mut() else { return };
    s.reservations.remove(&base);
    s.layouts.retain(|l| l.range.0 != base);
    s.skipped.retain(|r| r.0 != base);
}

/// Invalidates any cached alias-pool layout overlapping `[at, at + len)` when
/// physical pages inside a reservation are unmapped or remapped. Existing
/// placed textures retain their `Arc<PlacementHeap>` until dropped.
pub(crate) fn remapped(at: usize, len: usize) {
    if at == 0 {
        return;
    }
    let end = if len == 0 { at.saturating_add(1) } else { at.saturating_add(len) };
    let mut g = state();
    let Some(s) = g.as_mut() else { return };
    let mut bumped = Vec::new();
    for (&start, &mut (rend, ref mut generation)) in &mut s.reservations {
        if start < end && rend > at {
            *generation = NEXT_GEN.fetch_add(1, Ordering::Relaxed);
            bumped.push((start, rend));
        }
    }
    if !bumped.is_empty() {
        s.layouts.retain(|l| !bumped.contains(&l.range));
        s.skipped.retain(|r| !bumped.contains(&(r.0, r.1)));
    }
}

/// Registers a live target texture created at `[address, end)`.
pub(crate) fn member(object: usize, address: usize, end: usize, desc: ResourceDesc) {
    if address == 0 || end <= address {
        return;
    }
    let mut g = state();
    let s = g.get_or_insert_with(State::default);
    s.members.insert(address, Member { object, end, desc });
}

/// Removes a target texture on `Resource::drop`.
pub(crate) fn gone(object: usize, address: usize) {
    if address == 0 {
        return;
    }
    let mut g = state();
    let Some(s) = g.as_mut() else { return };
    if s.members.get(&address).is_some_and(|m| m.object == object) {
        s.members.remove(&address);
    }
}

/// Packs resources largest-first at the lowest aligned offset where every
/// overlapping placed resource satisfies `shares[i][j] == true`.
///
/// `items` is `(size, align, sort_key)` per member; returns `(offsets, total_bytes)`.
pub(crate) fn pack_aliased_members(items: &[(u64, u64, usize)], shares: &[Vec<bool>]) -> (Vec<u64>, u64) {
    let n = items.len();
    if n == 0 {
        return (Vec::new(), 0);
    }
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(items[i].0), items[i].2));

    let mut placed: Vec<(u64, u64, usize)> = Vec::with_capacity(n);
    let mut ends: Vec<u64> = vec![0];
    let mut offsets = vec![0u64; n];
    let mut max_align = PAGE as u64;

    for &i in &order {
        let (size, align, _) = items[i];
        let align = align.max(1);
        max_align = max_align.max(align);
        let at = ends
            .iter()
            .map(|&e| e.next_multiple_of(align))
            .find(|&cand| {
                placed
                    .iter()
                    .all(|&(from, to, j)| to <= cand || from >= cand.saturating_add(size) || shares[i][j])
            })
            .unwrap_or(0);
        offsets[i] = at;
        let end = at.saturating_add(size);
        placed.push((at, end, i));
        if let Err(pos) = ends.binary_search(&end) {
            ends.insert(pos, end);
        }
    }

    let top = placed
        .iter()
        .map(|&(_, end, _)| end)
        .max()
        .unwrap_or(0)
        .max(PAGE as u64)
        .next_multiple_of(max_align);
    (offsets, top)
}

/// Returns the `(PlacementHeap, offset)` for placing a private target texture
/// at `memory` with Metal descriptor `want`, or `None` to allocate normally.
pub(crate) fn place(memory: usize, want: &TextureArgs) -> Option<(Arc<PlacementHeap>, u64)> {
    if !enabled() || memory == 0 {
        return None;
    }
    let mapped_pages = *MAPPED_PAGES.get()?;
    let want_key = TexKey::from_args(want);

    let mut g = state();
    let s = g.as_mut()?;
    let (&res_start, &(res_end, generation)) = s
        .reservations
        .range(..=memory)
        .next_back()
        .filter(|&(_, &(end, _))| memory < end)?;
    let range = (res_start, res_end);

    if !s.layouts.iter().any(|l| l.range == range && l.generation == generation) {
        if s.skipped.contains(&(range.0, range.1, generation)) {
            return None;
        }
        let member_count = s.members.range(range.0..range.1).count();
        if member_count < 2 {
            return None;
        }
        let mut pages = Vec::new();
        if !mapped_pages(range.0, range.1, &mut pages) {
            // `xmem` physical lock was busy; retry on a subsequent allocation.
            return None;
        }
        if pages.is_empty() {
            return None;
        }
        let m = super::metal()?;
        match lay_out(m, &s.members, range, generation, &pages) {
            LayOut::Packed(layout) => s.layouts.push(layout),
            LayOut::Skip => {
                s.skipped.push((range.0, range.1, generation));
                return None;
            }
        }
    }

    let layout = s.layouts.iter().find(|l| l.range == range && l.generation == generation)?;
    let slot = layout.places.get(&memory)?;
    if slot.key != want_key {
        return None;
    }
    Some((Arc::clone(&layout.heap), slot.offset))
}

enum LayOut {
    Packed(Layout),
    Skip,
}

fn lay_out(
    m: &super::Metal,
    members: &BTreeMap<usize, Member>,
    range: (usize, usize),
    generation: u64,
    pages: &[(usize, [usize; 2])],
) -> LayOut {
    struct One {
        address: usize,
        key: TexKey,
        size: u64,
        align: u64,
    }

    let mut ones: Vec<One> = Vec::new();
    // Map each 64 KiB physical page to `(member_idx, byte_lo, byte_hi)` within
    // that page so two live targets packed at disjoint sub-page offsets inside
    // one 64 KiB physical page are never falsely marked as aliased.
    let mut by_page: HashMap<[usize; 2], Vec<(usize, usize, usize)>> = HashMap::new();

    for (&address, mem) in members.range(range.0..range.1) {
        let Some(args) = super::texture::target_texture_args(&mem.desc) else {
            continue;
        };
        let first = pages.partition_point(|p| p.0 < (address & !(PAGE - 1)));
        let idx = ones.len();
        let mut any_page = false;
        for &(va, phys) in pages[first..].iter().take_while(|p| p.0 < mem.end) {
            let lo = address.saturating_sub(va).min(PAGE);
            let hi = mem.end.saturating_sub(va).min(PAGE);
            if lo < hi {
                by_page.entry(phys).or_default().push((idx, lo, hi));
                any_page = true;
            }
        }
        if !any_page {
            continue;
        }
        let Some((size, align)) = m.texture_size_align(&args) else {
            by_page.values_mut().for_each(|v| v.retain(|&(i, _, _)| i != idx));
            continue;
        };
        ones.push(One {
            address,
            key: TexKey::from_args(&args),
            size,
            align,
        });
    }

    if ones.len() < 2 {
        return LayOut::Skip;
    }

    let (shares, shared_pages) = byte_overlap_matrix(ones.len(), &by_page);
    if shared_pages == 0 {
        return LayOut::Skip;
    }

    let own_bytes: u64 = ones.iter().map(|o| o.size).sum();
    let pack_in: Vec<(u64, u64, usize)> = ones.iter().map(|o| (o.size, o.align, o.address)).collect();
    let (offsets, heap_bytes) = pack_aliased_members(&pack_in, &shares);
    if heap_bytes == 0 || heap_bytes >= own_bytes {
        return LayOut::Skip;
    }

    let Some((handle, allocated)) = m.placement_heap(heap_bytes) else {
        tracing::warn!(
            start = format_args!("{:#x}", range.0),
            len = range.1 - range.0,
            bytes = heap_bytes,
            "metal alias pool: MTLHeapTypePlacement allocation failed; falling back to automatic heaps"
        );
        return LayOut::Skip;
    };

    let saved = own_bytes.saturating_sub(allocated);
    tracing::info!(
        start = format_args!("{:#x}", range.0),
        len_mib = (range.1 - range.0) >> 20,
        targets = ones.len(),
        shared_pages,
        own_mib = own_bytes >> 20,
        heap_mib = allocated >> 20,
        saved_mib = saved >> 20,
        "metal alias pool: packed physically-aliased targets into MTLHeapTypePlacement"
    );

    let heap = Arc::new(PlacementHeap::new(handle, allocated));
    let places = ones
        .into_iter()
        .enumerate()
        .map(|(i, o)| (o.address, PlacedSlot { offset: offsets[i], key: o.key }))
        .collect();

    LayOut::Packed(Layout {
        range,
        generation,
        heap,
        places,
    })
}

/// Builds the symmetric byte-overlap matrix across physical pages: two members
/// share physical memory only if they overlap in actual byte offset `[lo, hi)`
/// inside at least one shared 64 KiB physical page.
fn byte_overlap_matrix(
    n: usize,
    by_page: &HashMap<[usize; 2], Vec<(usize, usize, usize)>>,
) -> (Vec<Vec<bool>>, usize) {
    let mut shares = vec![vec![false; n]; n];
    let mut shared_pages = 0usize;
    for group in by_page.values() {
        if group.len() < 2 {
            continue;
        }
        let mut page_shared = false;
        for a in 0..group.len() {
            let (i, lo_i, hi_i) = group[a];
            for &(j, lo_j, hi_j) in &group[a + 1..] {
                if i != j && lo_i < hi_j && lo_j < hi_i {
                    shares[i][j] = true;
                    shares[j][i] = true;
                    page_shared = true;
                }
            }
        }
        if page_shared {
            shared_pages += 1;
        }
    }
    (shares, shared_pages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_subpage_disjoint_targets_do_not_overlap() {
        // Targets 0 ([0..32K)) and 1 ([32K..64K)) live inside the SAME 64 KiB
        // physical page without sharing any byte; target 2 ([0..32K)) truly
        // aliases target 0 (but not target 1).
        let mut by_page = HashMap::new();
        by_page.insert([1, 0], vec![(0, 0, 32 << 10), (1, 32 << 10, 64 << 10), (2, 0, 32 << 10)]);
        let (shares, shared_pages) = byte_overlap_matrix(3, &by_page);
        assert_eq!(shared_pages, 1);
        assert!(!shares[0][1] && !shares[1][0], "disjoint sub-page targets must not alias");
        assert!(!shares[1][2] && !shares[2][1], "disjoint sub-page targets must not alias");
        assert!(shares[0][2] && shares[2][0], "overlapping sub-page targets alias");

        let items = [
            (64 << 10, 64 << 10, 0x1000),
            (64 << 10, 64 << 10, 0x2000),
            (64 << 10, 64 << 10, 0x3000),
        ];
        let (offsets, total) = pack_aliased_members(&items, &shares);
        assert_eq!(offsets[0], 0);
        assert_eq!(offsets[2], 0, "true alias shares offset 0");
        assert_eq!(offsets[1], 64 << 10, "disjoint sub-page target must not overlap");
        assert_eq!(total, 128 << 10);
    }

    #[test]
    fn pack_aliased_members_overlaps_only_page_sharing_targets() {
        // 4 targets:
        // 0: 4 MiB, shares pages with 1 and 2 (NOT 3)
        // 1: 4 MiB, shares pages with 0 (NOT 2 or 3)
        // 2: 2 MiB, shares pages with 0 (NOT 1 or 3)
        // 3: 2 MiB, shares pages with nobody (always live alongside 0, 1, 2)
        let mib = 1u64 << 20;
        let items = [
            (4 * mib, 64 << 10, 0x1000),
            (4 * mib, 64 << 10, 0x2000),
            (2 * mib, 64 << 10, 0x3000),
            (2 * mib, 64 << 10, 0x4000),
        ];
        let mut shares = vec![vec![false; 4]; 4];
        shares[0][1] = true;
        shares[1][0] = true;
        shares[0][2] = true;
        shares[2][0] = true;

        let (offsets, total) = pack_aliased_members(&items, &shares);
        assert_eq!(offsets.len(), 4);
        // Check invariant: every non-sharing pair MUST NOT overlap.
        for i in 0..4 {
            assert_eq!(offsets[i] % items[i].1, 0, "target {i} must respect alignment");
            let a0 = offsets[i];
            let a1 = a0 + items[i].0;
            for j in (i + 1)..4 {
                let b0 = offsets[j];
                let b1 = b0 + items[j].0;
                let overlaps = a0 < b1 && b0 < a1;
                if !shares[i][j] {
                    assert!(!overlaps, "non-sharing targets {i} ({a0}..{a1}) and {j} ({b0}..{b1}) overlapped!");
                }
            }
        }
        // 0 and 1 share -> both can sit at 0 (4 MiB), 2 does not share with 1 -> 4..6 MiB,
        // 3 shares with nobody -> 6..8 MiB => total 8 MiB instead of 12 MiB!
        assert_eq!(offsets[0], 0);
        assert_eq!(offsets[1], 0);
        assert_eq!(total, 8 * mib, "expected 12 MiB own -> 8 MiB packed");
    }
}
