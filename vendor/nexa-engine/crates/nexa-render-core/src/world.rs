//! Render-side world state: SoA node/instance tables, resource registries,
//! and typed deltas (R2.5-B per user correction — replaces the prototype
//! fat-`ObjectData` model, which remains only as git history).
//!
//! Structure:
//!
//! ```text
//! RenderWorld
//! ├─ nodes      : NodeTable            (spatial + visibility + spawn order)
//! ├─ panels     : sparse PanelInstance per node
//! ├─ images     : sparse ImageInstance  = core TextureHandle
//! ├─ texts      : sparse TextInstance   = TextRunHandle + style
//! └─ resources  : texture metadata + text-run content (NO pixels here)
//! ```
//!
//! Pixels never live in this crate. `TextureEvent::Upload` carries a payload
//! snapshot through the *delta*; persistent pixel storage is backend mirror
//! state keyed by [`TextureHandle`] (CPU: `Arc<Vec<u32>>`, wgpu: texture,
//! Vulkan: image + allocation).
//!
//! Paint order: every live instance carries a producer-supplied [`PaintKey`]
//! (`order`, `layer`); render-core sorts by it ascending and interprets neither
//! field. Producers reproduce legacy painter order by emitting
//! `(spawn_order, class)` pairs.

use std::sync::Arc;

use crate::{Bounds, DamageRect, PanelStyle, TextStyle};

// ---------------------------------------------------------------------------
// YUV color metadata (R4A-P2: moved verbatim from the engine's
// `image/rect/types.rs`; the engine re-exports these via `rect::types`).
// ---------------------------------------------------------------------------

/// YUV range of the source content.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum YuvRange {
    /// Full range (0-255), common for PC content, some streaming.
    Full,
    /// Limited range (Y: 16-235, UV: 16-240), standard for broadcast/video files.
    Limited,
}
/// Color matrix used for YUV→RGB conversion.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ColorMatrix {
    /// BT.601 coefficients (SD content, older video).
    Bt601,
    /// BT.709 coefficients (HD/UHD content, modern video).
    Bt709,
    /// BT.2020 coefficients (HDR/UHD wide-gamut content).
    Bt2020,
}

/// Resampling-filter hint carried by [`TextureEvent::UploadNv12`].
///
/// Three-value neutral encoding of the producer rect's filter selection — the
/// same collapse the engine's async upload worker publishes
/// (`async_upload.rs` `FILTER_HINT_NORMAL/NEAREST/BILINEAR`): `Normal` covers
/// every Lanczos3-class filter, `Bilinear` the hardware-bilinear case, and
/// `Nearest` the nearest-neighbor case. The backend maps this 1:1 onto its
/// resampling method; the NV12 conversion machinery itself only consumes the
/// nearest-vs-filterable distinction for its resize-mode selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nv12FilterHint {
    /// Lanczos3-class filterable filter (the engine default).
    Normal,
    /// Hardware-bilinear sampling.
    Bilinear,
    /// Nearest-neighbor sampling.
    Nearest,
}

// ---------------------------------------------------------------------------
// Handles
// ---------------------------------------------------------------------------

/// Identifies one text-run resource in the run table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TextRunHandle {
    pub index: u32,
    pub generation: u32,
}

// ---------------------------------------------------------------------------
// Node / spatial table
// ---------------------------------------------------------------------------

/// Spatial + visibility record for one render node.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpatialRecord {
    /// Top-left placement (raw logical values; damage tests use these with
    /// floor/ceil exactly like the legacy kernels).
    pub x: f32,
    pub y: f32,
    pub w: u32,
    pub h: u32,
    pub bounds: Bounds,
    pub visible: bool,
    /// Monotonic creation sequence; producers combine it with a class value
    /// to form each instance's stable [`PaintKey`].
    pub spawn_order: u32,
    /// Which render output this node belongs to (R4C-A2 1b ABI amendment).
    /// DEFAULT [`OutputSelector::All`] = every pre-amendment behavior;
    /// routing a node routes every primitive attached to it. Reassignment
    /// is an ordinary node mutation (no resource churn).
    pub output: OutputSelector,
}

/// Generational slot table for spatial records.
///
/// Invariants (unchanged from the prototype, still contractual): slots are
/// stable; removal bumps generation and recycles via free list; NO
/// swap-remove ever; stale generations rejected, never aliased.
#[derive(Debug, Clone, Default)]
pub struct NodeTable {
    entries: Vec<Option<SpatialRecord>>,
    generations: Vec<u32>,
    free: Vec<u32>,
    live: usize,
    next_spawn_order: u32,
}

impl NodeTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn len(&self) -> usize {
        self.live
    }

    pub const fn is_empty(&self) -> bool {
        self.live == 0
    }

    pub fn create(&mut self, mut record: SpatialRecord) -> crate::RenderNodeId {
        // Checked creation-order increment BEFORE any mutation: exhaustion
        // must refuse before the free-list pop / Vec growth below are
        // half-applied, and release builds must not silently wrap. u32::MAX
        // is the exhaustion sentinel; a fully empty table (entries are the
        // emptiness authority — the free ledger is not) restarts the order
        // space at 0.
        let (spawn_order, next_spawn_order) = match self.next_spawn_order.checked_add(1) {
            Some(next) => (self.next_spawn_order, next),
            None => {
                assert!(
                    self.entries.iter().all(Option::is_none),
                    "NodeTable::create: creation-order exhausted (u32::MAX) with live nodes"
                );
                (0, 1)
            }
        };
        let (index, generation) = match self.free.pop() {
            Some(index) => {
                let generation = self.generations[index as usize];
                (index, generation)
            }
            None => {
                let index = self.entries.len() as u32;
                self.entries.push(None);
                self.generations.push(0);
                (index, 0)
            }
        };
        record.spawn_order = spawn_order;
        self.next_spawn_order = next_spawn_order;
        self.entries[index as usize] = Some(record);
        self.live += 1;
        crate::RenderNodeId { index, generation }
    }

    pub fn update(&mut self, id: crate::RenderNodeId, record: SpatialRecord) -> bool {
        let slot = id.index as usize;
        if slot >= self.entries.len()
            || self.generations[slot] != id.generation
            || self.entries[slot].is_none()
        {
            return false;
        }
        // spawn_order is identity, not per-frame data: preserve it.
        let mut record = record;
        record.spawn_order = self.entries[slot].as_ref().unwrap().spawn_order;
        self.entries[slot] = Some(record);
        true
    }

    pub fn remove(&mut self, id: crate::RenderNodeId) -> bool {
        let slot = id.index as usize;
        if slot >= self.entries.len() || self.generations[slot] != id.generation {
            return false;
        }
        if self.entries[slot].is_none() {
            return false;
        }
        self.entries[slot] = None;
        // Terminal generation (`u32::MAX`): retire the payload but seal the
        // slot in place — never wrap the counter back to 0 and never return
        // the index to the free list (either would alias a future occupant).
        // A quarantined slot is unreachable to `create`: it is not popped
        // from `free`, and the table only ever grows past it.
        if let Some(next) = self.generations[slot].checked_add(1) {
            self.generations[slot] = next;
            self.free.push(id.index);
        }
        self.live -= 1;
        true
    }

    pub fn get(&self, id: crate::RenderNodeId) -> Option<&SpatialRecord> {
        let slot = id.index as usize;
        if slot >= self.entries.len() || self.generations[slot] != id.generation {
            return None;
        }
        self.entries[slot].as_ref()
    }

    /// Number of allocated slots (live + recycled).
    pub const fn entries_len(&self) -> usize {
        self.entries.len()
    }

    /// Grows the slot array by one empty (dead) slot; mirror-side adoption aid.
    pub fn push_empty_slot(&mut self) {
        self.entries.push(None);
        self.generations.push(0);
    }

    /// True when the slot holds a live record with the given generation.
    pub fn is_slot_live(&self, index: usize) -> bool {
        self.entries
            .get(index)
            .map(|s| s.is_some())
            .unwrap_or(false)
    }

    pub fn is_live(&self, id: crate::RenderNodeId) -> bool {
        self.get(id).is_some()
    }

    /// Remaining assignable creation-order space: `u32::MAX` minus the current
    /// counter, i.e. how many further ordinary [`Self::create`] calls can still
    /// be satisfied. Zero means the counter sits on the `u32::MAX` exhaustion
    /// sentinel and the next create with live nodes refuses. A cold
    /// administrative read: no allocation, no state change.
    pub fn creation_order_headroom(&self) -> usize {
        (u32::MAX - self.next_spawn_order) as usize
    }

    /// Collects every LIVE node's full identity plus its current `spawn_order`
    /// into `out` — cleared first and refilled in place (no intermediate Vec,
    /// no sort, no clone). Entries arrive in ascending slot index (the table's
    /// own iteration order), each carrying its CURRENT generation, so a
    /// recycled slot reports the recreated identity rather than the retired
    /// one. A caller-owned scratch buffer makes repeated calls allocation-free.
    ///
    /// This is the read half of [`Self::rebase_creation_orders`]: the caller
    /// derives its new-order plan from this snapshot. Watch the plan's ORDER —
    /// [`Self::rebase_creation_orders`] requires ascending OLD `spawn_order`,
    /// which is not slot-ascending once a slot has been recycled.
    pub fn collect_creation_orders(&self, out: &mut Vec<(crate::RenderNodeId, u32)>) {
        out.clear();
        for (index, record) in self.iter_occupied() {
            out.push((
                crate::RenderNodeId {
                    index,
                    generation: self.generation_at(index),
                },
                record.spawn_order,
            ));
        }
    }

    /// Cold administrative compaction of the creation chronology: rewrites the
    /// live nodes' `spawn_order` to the `orders` plan and advances the counter
    /// to `next`. Returns `false` — leaving every field bit-identical — when
    /// the plan is invalid.
    ///
    /// `orders` is a chronological plan of `(full live node id, new order)`
    /// pairs listed in ascending OLD-`spawn_order` order. The WHOLE plan is
    /// validated before anything is written:
    ///
    /// - `orders.len() == self.live` (exactly the live set; an empty plan is
    ///   valid only on an empty table);
    /// - every id is currently live at its exact generation — which, with the
    ///   length check, also forces every live node to appear exactly once;
    /// - the OLD orders strictly ascend along the plan (together with liveness
    ///   and the count, this makes a stale or duplicated plan impossible);
    /// - the NEW orders strictly ascend along the plan;
    /// - every new order is `< next`, so `next` stays an unassigned ceiling —
    ///   `u32::MAX` is the legal exhaustion sentinel and is never assigned to
    ///   a node.
    ///
    /// On success ONLY `spawn_order` and `next_spawn_order` change: identities,
    /// generations, the free ledger, `live`, and every other record field are
    /// untouched, and the next [`Self::create`] takes exactly `next` (or
    /// refuses when `next == u32::MAX` and nodes are live).
    ///
    /// # Caller-owned coordination (this method cannot perform it)
    ///
    /// Reassigning chronology is a world-level step, so the CALLER must, in the
    /// same quiescent step, (a) synchronize every instance `PaintKey::order` —
    /// and any backend mirror that cached one — with the new node orders, and
    /// (b) reserve the slots pending creates would take so no create can
    /// interleave between planning and this call. Call it AFTER the planned
    /// retirements have been applied. This method preserves ONLY NodeTable
    /// identity and chronology: it never reads or writes instances, resources,
    /// mirrors, or deltas.
    pub fn rebase_creation_orders(
        &mut self,
        orders: &[(crate::RenderNodeId, u32)],
        next: u32,
    ) -> bool {
        if orders.len() != self.live {
            return false;
        }
        let mut previous_old: Option<u32> = None;
        let mut previous_new: Option<u32> = None;
        for &(id, new_order) in orders {
            let Some(record) = self.get(id) else {
                return false;
            };
            let ascending_old = previous_old.is_none_or(|prev| record.spawn_order > prev);
            let ascending_new = previous_new.is_none_or(|prev| new_order > prev);
            if !ascending_old || !ascending_new || new_order >= next {
                return false;
            }
            previous_old = Some(record.spawn_order);
            previous_new = Some(new_order);
        }
        // The plan is fully valid: write the exact slots (liveness and bounds
        // were just proven and nothing mutates in between), then advance the
        // counter. These two writes are the entire effect of a rebase.
        for &(id, new_order) in orders {
            self.entries[id.index as usize]
                .as_mut()
                .expect("rebase plan validated live before mutation")
                .spawn_order = new_order;
        }
        self.next_spawn_order = next;
        true
    }

    /// Mirror-side adoption: a created-in-delta node takes the source table's
    /// exact generation and record (spawn order included) verbatim. Handles
    /// both fresh and recycled dead slots; live slots are plain updates.
    pub(crate) fn adopt(
        &mut self,
        id: crate::RenderNodeId,
        record: SpatialRecord,
        free_hint: &mut usize,
    ) {
        let slot = id.index as usize;
        if slot >= self.generations.len() || self.generations[slot] != id.generation {
            return;
        }
        let was_live = self.entries[slot].is_some();
        if !was_live {
            self.live += 1;
            // Generation zero has never retired: checked removal increments
            // it before adding the slot to `free`, and exhaustion never wraps.
            // Such fresh slots cannot occur in this ledger at all.
            if id.generation != 0 {
                // Source creation pops a prior free prefix in reverse order;
                // this delta's removals may now follow that prefix. Carry the
                // last removal position across this batch, not across frames.
                // Checked retirement makes free indices unique, so a hinted
                // match is exactly the old position + swap_remove operation.
                let position = free_hint
                    .checked_sub(1)
                    .filter(|&pos| self.free.get(pos) == Some(&id.index))
                    .or_else(|| {
                        (self.free.get(*free_hint) == Some(&id.index)).then_some(*free_hint)
                    })
                    .or_else(|| {
                        self.free
                            .len()
                            .checked_sub(1)
                            .filter(|&pos| self.free[pos] == id.index)
                    })
                    .or_else(|| self.free.iter().position(|&f| f == id.index));
                if let Some(pos) = position {
                    self.free.swap_remove(pos);
                    *free_hint = pos;
                }
            }
        }
        self.entries[slot] = Some(record);
    }

    pub(crate) fn generation_at(&self, index: u32) -> u32 {
        self.generations.get(index as usize).copied().unwrap_or(0)
    }

    /// Mirror-side removal: bumps the generation whenever it matches, even if
    /// the slot was never materialized locally (the delta proves the source
    /// freed it). Returns true when the removal was applied.
    pub(crate) fn mirror_remove(&mut self, id: crate::RenderNodeId) -> bool {
        let slot = id.index as usize;
        if slot >= self.generations.len() || self.generations[slot] != id.generation {
            return false;
        }
        let had_entry = self.entries[slot].take().is_some();
        if had_entry {
            self.live -= 1;
        }
        // Mirror-follows-source parity with `remove`: at the terminal
        // generation retire the payload and seal the slot in place (no wrap to
        // 0, no index recycled) so the mirror generation can never diverge
        // from a source that quarantined the same slot.
        if let Some(next) = self.generations[slot].checked_add(1) {
            self.generations[slot] = next;
            if had_entry {
                self.free.push(id.index);
            }
        }
        true
    }
    /// Ascending slot iteration over live records.
    pub fn iter_occupied(&self) -> impl Iterator<Item = (u32, &SpatialRecord)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.as_ref().map(|r| (i as u32, r)))
    }
}

// ---------------------------------------------------------------------------
// Sparse instance tables
// ---------------------------------------------------------------------------

/// Producer-owned paint ordering key. `order` typically tracks spawn order;
/// `layer` is a class value the producer defines — render-core sorts by the
/// pair ascending and never interprets either field.
///
/// Uniqueness contract: keys must be globally unique among instances planned
/// in the same frame — alpha blending is order-sensitive, so duplicate keys
/// leave blend order ambiguous. Render-core still sorts deterministically
/// (equal keys break by node id) to contain producer bugs, and debug builds
/// assert uniqueness in [`RenderWorld::collect_paint_plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PaintKey {
    pub order: u64,
    pub layer: u16,
}

/// Rounded-panel underlay for a node.
#[derive(Debug, Clone, PartialEq)]
pub struct PanelInstance {
    pub style: PanelStyle,
    pub paint_key: PaintKey,
}

/// Image draw bound to a texture resource handle.
///
/// R4C-A2-ii pass-2 (user ruling 2026-09-05, Row 3 APPROVE-with-revision):
/// `resampling` is the INSTANCE-scoped presentation policy — "how should
/// this resource be presented at this size?" — NOT texture metadata. A
/// texture upload answers "what pixels/resource is this?"; the same source
/// texture may legitimately appear in multiple instances at different
/// scales with different policies in one frame. Producers difference-gate
/// zoom/filter changes as `images_set` only (never a fake texture event);
/// backends key their derived-resize caches on (texture, revision, target
/// extent, policy).
#[derive(Debug, Clone, PartialEq)]
pub struct ImageInstance {
    pub texture: crate::TextureHandle,
    /// Instance-scoped resampling policy (see [`crate::ImageResampling`]).
    pub resampling: crate::ImageResampling,
    pub paint_key: PaintKey,
}

/// Text draw bound to a shaped-run resource plus styling.
#[derive(Debug, Clone, PartialEq)]
pub struct TextInstance {
    pub run: TextRunHandle,
    pub style: TextStyle,
    pub paint_key: PaintKey,
}

/// Instance rows are stored as three index-parallel `Vec`s rather than one
/// interleaved row struct: the payload array, the per-row node generation
/// (`u32`), and a **lazily-allocated** terminal-sealing bitmap. Splitting the
/// `u32` generation out of the row drops the alignment padding an interleaved
/// `{ generation: u32, instance: Option<T> }` row paid (4 B/row on 8-aligned
/// payloads); the seal bitmap costs one bit per row and is only allocated once
/// a row actually reaches `u32::MAX`, so ordinary tables never pay for it.
/// Row *element* width is the only quantity this changes.
///
/// A row's stored generation keeps tracking the node table so stale events
/// stay rejected across slot recycling. At `u32::MAX` the generation cannot be
/// bumped again without wrapping (which would alias a stale `0` generation
/// onto a live row), so the row is instead *terminally sealed*: the payload is
/// taken, the generation stays `u32::MAX`, and the seal bit rejects every
/// further same-generation mutation until `ensure_generation` re-arms the row
/// from the authoritative node generation.
macro_rules! sparse_instance_table {
    ($name:ident, $item:ty, $doc:literal) => {
        #[doc = $doc]
        #[derive(Debug, Clone, Default)]
        pub struct $name {
            /// Payload rows, index-parallel with `generations`.
            slots: Vec<Option<$item>>,
            /// The node generation each row is bound to; grown in lockstep
            /// with `slots`.
            generations: Vec<u32>,
            /// Terminal-sealing bitmap, one bit per row. Lazily allocated:
            /// empty until the first `u32::MAX` removal.
            terminal_sealed: Vec<u64>,
            /// Count of currently occupied `Some(_)` slots.
            live: usize,
        }

        impl $name {
            /// Returns the number of live instances in $O(1)$.
            pub const fn len(&self) -> usize {
                self.live
            }

            /// Returns `true` when no live instances are present.
            pub const fn is_empty(&self) -> bool {
                self.live == 0
            }
            /// Generation-checked lookup: returns the instance only when the
            /// row exists, its stored generation equals `id.generation`, and
            /// it is not terminally sealed. A recreated node (bumped
            /// generation) never sees the previous occupant's instance.
            pub fn get(&self, id: crate::RenderNodeId) -> Option<&$item> {
                let slot = id.index as usize;
                if self.generations.get(slot).copied() != Some(id.generation)
                    || self.is_sealed(slot)
                {
                    return None;
                }
                self.slots.get(slot).and_then(Option::as_ref)
            }

            /// Generation-checked write: binds `item` to `id`'s exact node
            /// generation. `false` = stale generation, terminally sealed row,
            /// or absent slot (the table never grows on its own); the table is
            /// left untouched.
            pub fn set(&mut self, id: crate::RenderNodeId, item: $item) -> bool {
                let slot = id.index as usize;
                if self.generations.get(slot).copied() != Some(id.generation)
                    || self.is_sealed(slot)
                {
                    return false;
                }
                if self.slots[slot].replace(item).is_none() {
                    self.live += 1;
                }
                true
            }

            /// Generation-checked removal: frees the row's instance AND bumps
            /// the stored generation, sealing the slot against every further
            /// same-generation mutation. A stale in-flight remove (or a
            /// duplicated event arriving after slot recycling) can therefore
            /// never kill a newer occupant: the newer occupant lives under a
            /// different generation than the stale handle's. A gen-matching
            /// row with no instance still seals but reports `false`; later
            /// legitimate sets re-bind the generation through
            /// [`Self::ensure_generation`] before writing.
            ///
            /// At `u32::MAX` the generation cannot be bumped without wrapping
            /// onto a stale `0`, so the row is terminally sealed instead: the
            /// payload is taken, the generation is left at `u32::MAX`, and the
            /// seal bit rejects every later same-generation remove/set.
            pub fn remove(&mut self, id: crate::RenderNodeId) -> bool {
                let slot = id.index as usize;
                if self.generations.get(slot).copied() != Some(id.generation)
                    || self.is_sealed(slot)
                {
                    return false;
                }
                let freed = self.slots[slot].take().is_some();
                if freed {
                    self.live -= 1;
                }
                if self.generations[slot] == u32::MAX {
                    self.seal(slot);
                } else {
                    self.generations[slot] += 1;
                }
                freed
            }

            /// Ascending slot iteration over live entries (rows holding an
            /// instance), yielding each bound to its full node id.
            /// Insertion-order aid; painters sort by paint key instead.
            pub fn iter(&self) -> impl Iterator<Item = (crate::RenderNodeId, &$item)> {
                self.slots.iter().enumerate().filter_map(|(i, payload)| {
                    let inst = payload.as_ref()?;
                    Some((
                        crate::RenderNodeId {
                            index: i as u32,
                            generation: self.generations[i],
                        },
                        inst,
                    ))
                })
            }

            /// Mirror-side set-path aid: grows the payload and generation
            /// arrays to cover `index` (dead rows start at generation 0) and
            /// re-binds the stored generation from the authoritative node
            /// table, so adopted/recycled slots accept gen-checked sets while
            /// stale events cannot. Callers must guard with node liveness.
            ///
            /// The payload is never cleared here — a generation rebind leaves
            /// the row's instance in place, exactly as the interleaved
            /// representation did — and any terminal seal on the row is lifted,
            /// so a legitimate same-generation `u32::MAX` re-add passes
            /// through this path.
            pub(crate) fn ensure_generation(&mut self, index: u32, generation: u32) {
                while self.slots.len() <= index as usize {
                    self.slots.push(None);
                    self.generations.push(0);
                }
                self.generations[index as usize] = generation;
                self.clear_seal(index as usize);
            }

            /// True when `slot` is set in the terminal-sealing bitmap.
            fn is_sealed(&self, slot: usize) -> bool {
                self.terminal_sealed
                    .get(slot / 64)
                    .is_some_and(|word| word & (1u64 << (slot % 64)) != 0)
            }

            /// Sets `slot`'s terminal-sealing bit, allocating the bitmap on
            /// first use. Cold path only: reached exactly when a removal meets
            /// `u32::MAX`, never per-frame.
            fn seal(&mut self, slot: usize) {
                let word = slot / 64;
                if self.terminal_sealed.len() <= word {
                    self.terminal_sealed.resize(word + 1, 0);
                }
                self.terminal_sealed[word] |= 1u64 << (slot % 64);
            }

            /// Clears `slot`'s terminal-sealing bit when the bitmap exists.
            fn clear_seal(&mut self, slot: usize) {
                if let Some(word) = self.terminal_sealed.get_mut(slot / 64) {
                    *word &= !(1u64 << (slot % 64));
                }
            }
        }
    };
}

sparse_instance_table!(
    PanelTable,
    PanelInstance,
    "Sparse panel instances indexed by node slot."
);
sparse_instance_table!(
    ImageTable,
    ImageInstance,
    "Sparse image instances indexed by node slot."
);
sparse_instance_table!(
    TextTable,
    TextInstance,
    "Sparse text instances indexed by node slot."
);

/// One drawable resolved from the instance tables, tagged with its node.
#[derive(Debug)]
pub enum PaintSlot<'w> {
    Panel(&'w PanelInstance, crate::RenderNodeId),
    Image(&'w ImageInstance, crate::RenderNodeId),
    Text(&'w TextInstance, crate::RenderNodeId),
}

/// Discriminator for drawable instance types attached to a render node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum DrawKind {
    Panel = 0,
    Image = 1,
    Text = 2,
}

/// Compact 12-byte packed reference to an instance attached to a render node.
///
/// Layout:
/// - `node`: [`crate::RenderNodeId`] (8 bytes: index: u32, generation: u32)
/// - `kind`: [`DrawKind`] (1 byte: 0, 1, or 2)
/// - `_pad`: [u8; 3] (3 bytes padding for 4-byte alignment)
///
/// Total size is exactly 12 bytes; 20,000 active drawables take 234.4 KiB,
/// fitting entirely within CPU L2/L3 cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C)]
pub struct DrawRef {
    pub node: crate::RenderNodeId,
    pub kind: DrawKind,
    pub _pad: [u8; 3],
}

impl DrawRef {
    #[inline]
    pub const fn new(node: crate::RenderNodeId, kind: DrawKind) -> Self {
        Self {
            node,
            kind,
            _pad: [0; 3],
        }
    }
}

/// Structural paint-order mutation action recorded by index-aware mutation methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderChangeAction {
    /// New drawable inserted with an initial key.
    Insert { key: PaintKey },
    /// Existing drawable assigned a different key.
    Reposition { old_key: PaintKey, new_key: PaintKey },
    /// Drawable removed.
    Remove,
}

/// Sparse deduplicated worklist of paint-order structural mutations occurring
/// during extraction or delta application within an update epoch.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OrderChangeWorklist {
    pub changes: Vec<(DrawRef, OrderChangeAction)>,
    pub needs_bulk_rebuild: bool,
}

impl OrderChangeWorklist {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.changes.clear();
        self.needs_bulk_rebuild = false;
    }

    pub fn is_empty(&self) -> bool {
        !self.needs_bulk_rebuild && self.changes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.changes.len()
    }

    pub fn record_insert(&mut self, draw_ref: DrawRef, key: PaintKey) {
        self.changes.push((draw_ref, OrderChangeAction::Insert { key }));
    }

    pub fn record_reposition(&mut self, draw_ref: DrawRef, old_key: PaintKey, new_key: PaintKey) {
        if old_key != new_key {
            self.changes
                .push((draw_ref, OrderChangeAction::Reposition { old_key, new_key }));
        }
    }

    pub fn record_remove(&mut self, draw_ref: DrawRef) {
        self.changes.push((draw_ref, OrderChangeAction::Remove));
    }

    pub fn mark_needs_bulk_rebuild(&mut self) {
        self.needs_bulk_rebuild = true;
    }
}

// ---------------------------------------------------------------------------
// Resource registries (metadata + content only; never pixels in core)
// ---------------------------------------------------------------------------

/// Texture resource metadata. Pixel storage is backend-mirror state.
///
/// Every field — including `format` — participates in texture identity: an
/// upload whose meta differs in any field against a live same-generation
/// handle is metadata drift (asserted in debug builds, then followed
/// mirror-falls-in-with-source in [`RenderWorld::apply_delta`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureMeta {
    pub format: crate::TextureFormat,
    pub width: u32,
    pub height: u32,
    pub opaque: bool,
}

#[derive(Debug, Clone)]
struct TextureSlots {
    meta: Vec<Option<TextureMeta>>,
    generations: Vec<u32>,
    free: Vec<u32>,
}

impl std::default::Default for TextureSlots {
    fn default() -> Self {
        // Slot 0 is reserved for the fallback white texture, matching the
        // engine convention that texture_id 0 means "fallback".
        Self {
            meta: vec![Some(TextureMeta {
                format: crate::TextureFormat::Bgra8UnormSrgb,
                width: 1,
                height: 1,
                opaque: true,
            })],
            generations: vec![0],
            free: Vec::new(),
        }
    }
}

impl TextureSlots {
    fn alloc(&mut self, meta: TextureMeta) -> crate::TextureHandle {
        let (index, generation) = match self.free.pop() {
            Some(index) => {
                let generation = self.generations[index as usize];
                (index, generation)
            }
            None => {
                let index = self.meta.len() as u32;
                self.meta.push(None);
                self.generations.push(0);
                (index, 0)
            }
        };
        self.meta[index as usize] = Some(meta);
        crate::TextureHandle { index, generation }
    }

    fn free_handle(&mut self, handle: crate::TextureHandle) -> bool {
        let slot = handle.index as usize;
        if slot == 0 || slot >= self.meta.len() || self.generations[slot] != handle.generation {
            return false;
        }
        if self.meta[slot].is_none() {
            return false;
        }
        self.meta[slot] = None;
        // Terminal generation: retire the metadata but seal the slot in place
        // — never wrap the counter to 0 and never recycle the index.
        if let Some(next) = self.generations[slot].checked_add(1) {
            self.generations[slot] = next;
            self.free.push(handle.index);
        }
        true
    }

    fn meta(&self, handle: crate::TextureHandle) -> Option<&TextureMeta> {
        let slot = handle.index as usize;
        if slot >= self.meta.len() || self.generations[slot] != handle.generation {
            return None;
        }
        self.meta[slot].as_ref()
    }

    /// Mirror-side adoption: materializes `meta` at the handle's exact
    /// index/generation (delta-proven source state). Grows the table as
    /// needed, reclaims recycled free-list slots, and doubles as the
    /// mirror-follows-source overwrite for live same-generation handles.
    /// Slot 0 stays reserved for the fallback texture. Precondition: events
    /// arrive in producer-causal order; this is identity creation, not a
    /// generation-guarded update.
    fn adopt_texture_exact(&mut self, texture: crate::TextureHandle, meta: TextureMeta) {
        let slot = texture.index as usize;
        if slot == 0 {
            debug_assert!(false, "slot 0 is the reserved fallback texture");
            return;
        }
        while self.meta.len() <= slot {
            self.meta.push(None);
            self.generations.push(0);
        }
        self.generations[slot] = texture.generation;
        self.meta[slot] = Some(meta);
        // Checked retirement puts each dead slot in the ledger only once.
        // For its last element, pop preserves retain's exact survivor order.
        if self.free.last() == Some(&texture.index) {
            self.free.truncate(self.free.len() - 1);
        } else {
            self.free.retain(|&f| f != texture.index);
        }
    }
}

/// Text-run contents. Content swaps are `Arc<str>` pointer swaps: coarse
/// entity updates never deep-copy strings, and unchanged runs are O(1) no-ops.
#[derive(Debug, Clone, Default)]
pub struct TextRunTable {
    content: Vec<Option<Arc<str>>>,
    generations: Vec<u32>,
    free: Vec<u32>,
}

impl TextRunTable {
    fn alloc(&mut self, content: Arc<str>) -> TextRunHandle {
        let (index, generation) = match self.free.pop() {
            Some(index) => {
                let generation = self.generations[index as usize];
                (index, generation)
            }
            None => {
                let index = self.content.len() as u32;
                self.content.push(None);
                self.generations.push(0);
                (index, 0)
            }
        };
        self.content[index as usize] = Some(content);
        TextRunHandle { index, generation }
    }

    fn set(&mut self, handle: TextRunHandle, content: Arc<str>) -> bool {
        let slot = handle.index as usize;
        if slot >= self.content.len() || self.generations[slot] != handle.generation {
            return false;
        }
        if self.content[slot].is_none() {
            return false;
        }
        self.content[slot] = Some(content);
        true
    }

    fn free_handle(&mut self, handle: TextRunHandle) -> bool {
        let slot = handle.index as usize;
        if slot >= self.content.len() || self.generations[slot] != handle.generation {
            return false;
        }
        if self.content[slot].is_none() {
            return false;
        }
        self.content[slot] = None;
        // Terminal generation: retire the content but seal the slot in place
        // — never wrap the counter to 0 and never recycle the index.
        if let Some(next) = self.generations[slot].checked_add(1) {
            self.generations[slot] = next;
            self.free.push(handle.index);
        }
        true
    }

    pub fn content(&self, handle: TextRunHandle) -> Option<Arc<str>> {
        self.content_ref(handle).cloned()
    }

    fn content_ref(&self, handle: TextRunHandle) -> Option<&Arc<str>> {
        let slot = handle.index as usize;
        if slot >= self.content.len() || self.generations[slot] != handle.generation {
            return None;
        }
        self.content[slot].as_ref()
    }

    /// Mirror-side adoption: materializes `content` at the run's exact
    /// index/generation (delta-proven source state), growing the table and
    /// reclaiming recycled free-list slots as needed. Doubles as the
    /// mirror-follows-source overwrite for live same-generation runs that
    /// [`Self::set`] rejected because their row was absent locally.
    fn adopt_text_run_exact(&mut self, run: TextRunHandle, content: Arc<str>) {
        let slot = run.index as usize;
        while self.content.len() <= slot {
            self.content.push(None);
            self.generations.push(0);
        }
        self.generations[slot] = run.generation;
        self.content[slot] = Some(content);
        if self.free.last() == Some(&run.index) {
            self.free.truncate(self.free.len() - 1);
        } else {
            self.free.retain(|&f| f != run.index);
        }
    }
}

// ---------------------------------------------------------------------------
// Typed deltas
// ---------------------------------------------------------------------------

/// Sub-rectangle within a texture surface, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Texture resource event. Payloads travel through the delta only; receivers
/// keep their own persistent mirror storage.
///
/// # USER-APPROVED ABI AMENDMENT (R4C-A, "Widen frozen ABI", 2026-08-31)
///
/// The frozen texture-event surface was extended this session with the
/// dedicated [`TextureEvent::UploadNv12`] plane-payload variant, approved
/// explicitly by the user (option "Widen frozen ABI") so the crate's
/// GPU-resident `process_nv12_cached` path can ride `sync`. The exact
/// approved surface is the `UploadNv12` variant below: handle + source plane
/// dimensions + `YuvRange`/`ColorMatrix` (relocated core types, not
/// duplicated) + the two explicit planes + destination render size
/// (0 = source size, the engine async-route precedent) + the three-value
/// [`Nv12FilterHint`]. The flat-bytes `Upload` with
/// [`crate::TextureFormat::Nv12`] remains rejected by backends (misupload
/// guard): NV12 rides only the dedicated variant.
#[derive(Clone, Debug)]
pub enum TextureEvent {
    /// First presentation of a texture: metadata + full payload.
    Upload {
        texture: crate::TextureHandle,
        format: crate::TextureFormat,
        width: u32,
        height: u32,
        opaque: bool,
        data: std::sync::Arc<Vec<u8>>,
    },
    /// NV12 (semi-planar 4:2:0) full-frame upload — USER-APPROVED ABI
    /// AMENDMENT (R4C-A, 2026-08-31, see the enum doc). Carries the two
    /// planes EXPLICITLY (the tight-packing single-buffer assumption is not
    /// ABI-acceptable). Plane contract, matching the conversion machinery's
    /// `write_texture` layout: each plane is tightly packed — `y` holds at
    /// least `width * height` bytes (stride == `width`), `uv` holds the
    /// interleaved UV plane with at least `width * (height / 2)` bytes
    /// (stride == `width`, `height / 2` rows). `width`/`height` are the
    /// source luma dimensions and must be even. `dst_width`/`dst_height` are
    /// the render (destination) size, 0 meaning "source size" — producers
    /// derive them from the video rect exactly like the live rect path
    /// (aspect fit, 8192 cap). There is no region variant: the live NV12
    /// route has no region support (video frames update fully every frame),
    /// so NV12 regions stay rejected. NV12 has no alpha channel, so mirror
    /// metadata is adopted as opaque without an event field.
    UploadNv12 {
        texture: crate::TextureHandle,
        width: u32,
        height: u32,
        yuv_range: crate::YuvRange,
        color_matrix: crate::ColorMatrix,
        y: std::sync::Arc<Vec<u8>>,
        uv: std::sync::Arc<Vec<u8>>,
        dst_width: u32,
        dst_height: u32,
        filter: Nv12FilterHint,
    },
    /// Partial surface update; `data.len()` must equal the region pixel count
    /// times bytes-per-pixel for `format`; rows are tightly packed.
    UploadRegion {
        texture: crate::TextureHandle,
        format: crate::TextureFormat,
        region: TextureRegion,
        data: Vec<u8>,
    },
    Remove(crate::TextureHandle),
}

/// Text-run content event.
#[derive(Clone, Debug)]
pub enum TextRunEvent {
    Set {
        run: TextRunHandle,
        content: Arc<str>,
    },
    Free(TextRunHandle),
}

/// Fully typed reactive delta. Categories are independent: a transform change
/// touches only node records; a button-state change only a panel record; etc.
/// (Legacy scene flags currently feed coarse per-entity changes; the structure
/// is ready for finer SceneSystem flags without another ABI break.)
#[derive(Default, Debug, Clone)]
pub struct RenderDelta {
    pub nodes_created: Vec<(crate::RenderNodeId, SpatialRecord)>,
    pub nodes_updated: Vec<(crate::RenderNodeId, SpatialRecord)>,
    pub nodes_removed: Vec<crate::RenderNodeId>,

    pub panels_set: Vec<(crate::RenderNodeId, PanelInstance)>,
    pub panels_removed: Vec<crate::RenderNodeId>,

    pub images_set: Vec<(crate::RenderNodeId, ImageInstance)>,
    pub images_removed: Vec<crate::RenderNodeId>,

    pub texts_set: Vec<(crate::RenderNodeId, TextInstance)>,
    pub texts_removed: Vec<crate::RenderNodeId>,

    pub textures: Vec<TextureEvent>,
    pub text_runs: Vec<TextRunEvent>,

    pub dirty_rects: Vec<DamageRect>,
}

impl RenderDelta {
    pub const fn is_empty(&self) -> bool {
        self.nodes_created.is_empty()
            && self.nodes_updated.is_empty()
            && self.nodes_removed.is_empty()
            && self.panels_set.is_empty()
            && self.panels_removed.is_empty()
            && self.images_set.is_empty()
            && self.images_removed.is_empty()
            && self.texts_set.is_empty()
            && self.texts_removed.is_empty()
            && self.textures.is_empty()
            && self.text_runs.is_empty()
            && self.dirty_rects.is_empty()
    }

    pub fn clear(&mut self) {
        self.nodes_created.clear();
        self.nodes_updated.clear();
        self.nodes_removed.clear();
        self.panels_set.clear();
        self.panels_removed.clear();
        self.images_set.clear();
        self.images_removed.clear();
        self.texts_set.clear();
        self.texts_removed.clear();
        self.textures.clear();
        self.text_runs.clear();
        self.dirty_rects.clear();
    }
}

/// Borrowed, stack-only membership index over ONE delta's per-category
/// removal list.
///
/// `apply_delta`'s membership guards must answer, for every created/set id,
/// whether the same full `(index, generation)` identity appears in that
/// category's removal list. Testing it with `slice.contains` rescanned the
/// whole removal list per entry (`R*S`), which blocks ordinary mixed 100K/1M
/// workloads. When removals are ordered by full `(index, generation)` identity,
/// a borrowed binary search answers each probe
/// in `O(log S)` while owning nothing: no allocation, sorting, mutation,
/// caching, clone, or persistent state. Tiny and arbitrary (neither ascending
/// nor descending) lists keep the original linear scan — the explicitly
/// retained old worst case; this is not a claim of global optimality.
enum RemovalLookup<'a> {
    /// Empty removal list: membership is always `false`.
    Empty,
    /// Linear scan: tiny list, or one that is neither ascending nor
    /// descending. Exactly the original `slice.contains` behavior.
    Linear(&'a [crate::RenderNodeId]),
    /// Full `(index, generation)` identity sorted ascending: binary search.
    Ascending(&'a [crate::RenderNodeId]),
    /// Full `(index, generation)` identity sorted descending: binary search.
    Descending(&'a [crate::RenderNodeId]),
}

/// Ordering key for the full node identity, so membership compares
/// `(index, generation)` and never the slot index alone.
#[inline]
const fn removal_key(id: crate::RenderNodeId) -> (u32, u32) {
    (id.index, id.generation)
}

impl<'a> RemovalLookup<'a> {
    /// A bounded tiny-list heuristic, not a globally optimal crossover.
    /// Avoid ordering classification for these short removal lists.
    const LINEAR_THRESHOLD: usize = 16;

    /// Classifies `list` in at most two `O(S)` scans: empty → `Empty`; tiny or
    /// unordered → `Linear`; otherwise ascending/descending full identity.
    fn new(list: &'a [crate::RenderNodeId]) -> Self {
        if list.is_empty() {
            return Self::Empty;
        }
        if list.len() < Self::LINEAR_THRESHOLD {
            return Self::Linear(list);
        }
        if list
            .windows(2)
            .all(|pair| removal_key(pair[0]) <= removal_key(pair[1]))
        {
            return Self::Ascending(list);
        }
        if list
            .windows(2)
            .all(|pair| removal_key(pair[0]) >= removal_key(pair[1]))
        {
            return Self::Descending(list);
        }
        Self::Linear(list)
    }

    /// Exact membership: `true` iff `id`'s full identity is in the removal
    /// list. Equivalent to `list.contains(&id)` for every list shape.
    fn contains(&self, id: crate::RenderNodeId) -> bool {
        match *self {
            Self::Empty => false,
            Self::Linear(list) => list.contains(&id),
            Self::Ascending(list) => list
                .binary_search_by(|probe| removal_key(*probe).cmp(&removal_key(id)))
                .is_ok(),
            Self::Descending(list) => list
                .binary_search_by(|probe| removal_key(id).cmp(&removal_key(*probe)))
                .is_ok(),
        }
    }
}

// ---------------------------------------------------------------------------
// Frame parameters
// ---------------------------------------------------------------------------

/// Per-frame presentation parameters. Frame-scoped state only: the delta has
/// already been applied to mirrors via [`RenderWorld::apply_delta`]/[`super::Rhi::sync`]
/// before rendering — [`RenderFrame`] never carries one, and render
/// implementations must never mutate persistent mirror state.
/// Per-frame presentation intent, USER-APPROVED ABI WIDENING (R4C-A2-ii
/// PresentPolicy ruling, 2026-09-03). Same frame-input class as
/// `damage`/`full_redraw`/`viewport`: the producer declares how this frame
/// wants to be presented, the backend's pending frame REMEMBERS it, and
/// [`Rhi::present`] consumes the remembered policy — presentation intent is
/// never a `present()` argument and never mutable out-of-band renderer state
/// (a replaced pending frame's intent is replaced with it; presenting frame
/// A's policy with frame B is structurally impossible under the
/// single-outstanding-pending invariant).
///
/// - [`PresentPolicy::Paced`] (DEFAULT): the fixed-phase present grid —
///   render/wake jitter cannot reach the application cadence.
/// - [`PresentPolicy::Immediate`]: submit the moment the frame is ready
///   (no hold). Deliberately NOT named `LateLatchPolicy`: actual
///   late-latching means something stronger in OpenXR (predict display
///   time → late pose/view update → submit) and must not be overloaded with
///   today's window-present pacing switch.
///
/// CPU note: the neutral CPU path presents inline during `render`
/// (`NoPresent`); the DwmFlush vblank wait lives outside core-trait render
/// today (engine sites: apps/calculator/render.rs:538, frame_thread's
/// `vblank_waiter` at :714), so CPU `Immediate` is honestly equivalent to
/// CPU `Paced` for now — the policy is consumed, not faked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PresentPolicy {
    /// Fixed-phase present grid (DEFAULT — every pre-RenderFrame behavior).
    #[default]
    Paced,
    /// No hold: submit the instant the frame is ready.
    Immediate,
}

/// Identifies one render output (window/surface) that a frame renders to.
///
/// R4C-A2 1b implementation-discovered ABI amendment (user-approved): ONE
/// shared [`RenderWorld`] may contain content targeted at distinct render
/// outputs. The id is an OPAQUE, engine-owned allocation — monotonically
/// allocated and never reused after retirement (a retired id must never
/// alias a new output while nodes may still reference it). Core never
/// interprets it beyond equality; in particular no winit `WindowId` value
/// ever enters render-core.
///
/// `PRIMARY` is the default every pre-amendment construction used: a frame
/// without an explicit output renders the `All` + `PRIMARY`-targeted world
/// exactly as before (frozen goldens preserved by construction).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct RenderOutputId {
    pub value: u32,
}

impl RenderOutputId {
    /// The default output every pre-amendment frame rendered to.
    pub const PRIMARY: Self = Self { value: 0 };
}

/// Which render output(s) a node belongs to — carried on the NODE record
/// (not on any primitive instance and not on resource events: `PanelInstance`
/// / `ImageInstance` / `TextInstance` all attach to a node, so routing a node
/// routes every primitive on it; a texture upload remains "resource T
/// changed", never "window A's copy changed").
///
/// R4C-A2 1b ABI amendment semantics:
/// - [`OutputSelector::All`] (DEFAULT): renders on every output — all
///   pre-amendment behavior.
/// - [`OutputSelector::One(id)`]: renders ONLY on frames whose
///   [`RenderFrame::output`] equals `id` ("node N belongs to output A").
///
/// Filtering happens at RENDER time only: every mirror still syncs the
/// COMPLETE shared world (`sync` never filters — a mirror must never become
/// per-output state). Reassigning a node's output is an ordinary node
/// mutation: no texture replay, no re-extraction, no resource churn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputSelector {
    /// Renders on every render output (DEFAULT).
    #[default]
    All,
    /// Renders only on frames whose `RenderFrame::output` is this id.
    One(RenderOutputId),
}

impl OutputSelector {
    /// Render-time membership test for a frame rendering `output`.
    #[inline]
    pub fn targets(&self, output: RenderOutputId) -> bool {
        match self {
            Self::All => true,
            Self::One(id) => *id == output,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RenderFrame<'a> {
    pub viewport: crate::Viewport,
    /// True on first frame / resize / explicit invalidation (scene-owned policy).
    pub full_redraw: bool,
    /// Frame-scoped damage rects (screen space). Mirror mutation does NOT
    /// ride here — see `sync`.
    pub damage: &'a [crate::DamageRect],
    /// Per-frame presentation intent (see [`PresentPolicy`]). Paced = the
    /// legacy default for every pre-existing construction.
    pub present_policy: PresentPolicy,
    /// Which render output this frame renders (R4C-A2 1b ABI amendment).
    /// Defaults to [`RenderOutputId::PRIMARY`] — pre-amendment behavior
    /// renders the `All`-targeted world unchanged (the goldens' frames all
    /// default). Render-time output filtering consults this.
    pub output: RenderOutputId,
}

// ---------------------------------------------------------------------------
// World
// ---------------------------------------------------------------------------

/// Persistent CPU-side render truth (and, via [`RenderWorld::apply_delta`],
/// the shape every backend mirror keeps).
#[derive(Debug, Clone, Default)]
pub struct RenderWorld {
    pub nodes: NodeTable,
    pub panels: PanelTable,
    pub images: ImageTable,
    pub texts: TextTable,
    textures: TextureSlots,
    text_runs: TextRunTable,
    pub order_worklist: OrderChangeWorklist,
    pub paint_index: Vec<DrawRef>,
    scratch_sort: Vec<(PaintKey, DrawRef)>,
}

/// Read-only storage diagnostics for a [`RenderWorld`], produced by
/// [`RenderWorld::memory_metrics`].
///
/// A cold, quiescent-phase diagnostic: every figure is a total for the world
/// exactly as it stands at the call, so read it at a quiescent point (no
/// `apply_delta`/creation/removal in flight) when snapshots are compared.
/// Computing it is one O(total allocated slots) walk for the occupied and
/// payload counts — node liveness is the table's cached O(1) figure — and it
/// allocates nothing. Intended for tooling/inspection paths only: never
/// per-frame, never from the render or clock path.
///
/// # Accounting rules
///
/// - Every `*_capacity_bytes` field is the exact element-storage capacity of
///   the owned private `Vec`(s) it names: `capacity() *
///   size_of::<actual private element>()`, summed over every `Vec` the table
///   owns (element types verified against this module's structs). The
///   instance-row figures sum three index-parallel Vecs — payload rows, `u32`
///   generations, and the lazily-allocated seal bitmap. Capacity, not `len`:
///   the figure can exceed current contents after churn, because freed slots
///   retain storage. These are NOT allocator-usable sizes, committed bytes, or
///   RSS — those are not observable from this API and deliberately not
///   estimated.
/// - Count fields are slot/row lengths and occupancy, kept distinct from
///   the capacity bytes. Each subsystem's `generations` vec grows in
///   lockstep with its slot array by construction, so the length field also
///   gives the `generations` length. An instance table's `terminal_sealed`
///   bitmap is absent until a row reaches `u32::MAX`, so its bytes enter that
///   table's row figure only after such a terminal removal.
/// - `node_live` is the node table's cached live count, kept exact by
///   create/remove/adopt/mirror-remove. It is authoritative: no O(n) recount.
/// - `*_rows_populated` count instance rows whose slot currently holds
///   `Some(instance)` — STORAGE OCCUPANCY ONLY. A populated row may belong
///   to a dead or since-recreated node (and may reference a freed resource):
///   semantic liveness is the node table plus generation-checked
///   `get`/`is_live`, never this field.
/// - `texture_slots_occupied` includes the reserved fallback texture at
///   slot 0 (occupied in a fresh world).
/// - `text_shared_ref_bytes` sums, PER REFERENCE, the byte length of the
///   `Arc<str>` content each populated run slot points at. Two slots sharing
///   one allocation contribute twice — NOT deduplicated, because a
///   per-reference sum cannot attribute unique ownership from inside the
///   table — and `Arc` control blocks are excluded. The slots' own storage
///   is already counted by `text_run_content_capacity_bytes`.
/// - Coverage: these Vecs are the world's entire heap storage, plus the
///   shared `Arc<str>` payloads counted by reference above. Backend pixel
///   mirrors, GPU/texture storage, and producer/extractor caches are
///   separate owners and deliberately absent; their own readouts belong to
///   their own code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderWorldMemoryMetrics {
    /// Node slot-array storage: `entries` (`Vec<Option<SpatialRecord>>`).
    pub node_entries_capacity_bytes: usize,
    /// Node slot-array storage: `generations` (`Vec<u32>`).
    pub node_generations_capacity_bytes: usize,
    /// Node slot-array storage: `free` list (`Vec<u32>`).
    pub node_free_capacity_bytes: usize,
    /// Allocated node slots (`entries.len()`): live, free-listed, and
    /// pre-grown-but-unclaimed slots.
    pub node_slots: usize,
    /// Live nodes: the node table's cached live count (authoritative).
    pub node_live: usize,
    /// Recycled node slots on the free list.
    pub node_free_slots: usize,

    /// Panel rows storage: the index-parallel `slots` payload array
    /// (`Vec<Option<PanelInstance>>`), its `generations` (`Vec<u32>`), and —
    /// once allocated — its `terminal_sealed` seal bitmap (`Vec<u64>`).
    pub panel_rows_capacity_bytes: usize,
    /// Allocated panel rows (`slots.len()`).
    pub panel_rows: usize,
    /// Panel rows currently holding an instance (occupancy, not liveness).
    pub panel_rows_populated: usize,

    /// Image rows storage: the index-parallel `slots` payload array
    /// (`Vec<Option<ImageInstance>>`), its `generations` (`Vec<u32>`), and —
    /// once allocated — its `terminal_sealed` seal bitmap (`Vec<u64>`).
    pub image_rows_capacity_bytes: usize,
    /// Allocated image rows (`slots.len()`).
    pub image_rows: usize,
    /// Image rows currently holding an instance (occupancy, not liveness).
    pub image_rows_populated: usize,

    /// Text rows storage: the index-parallel `slots` payload array
    /// (`Vec<Option<TextInstance>>`), its `generations` (`Vec<u32>`), and —
    /// once allocated — its `terminal_sealed` seal bitmap (`Vec<u64>`).
    pub text_rows_capacity_bytes: usize,
    /// Allocated text rows (`slots.len()`).
    pub text_rows: usize,
    /// Text rows currently holding an instance (occupancy, not liveness).
    pub text_rows_populated: usize,

    /// Texture registry storage: `meta` (`Vec<Option<TextureMeta>>`).
    pub texture_meta_capacity_bytes: usize,
    /// Texture registry storage: `generations` (`Vec<u32>`).
    pub texture_generations_capacity_bytes: usize,
    /// Texture registry storage: `free` list (`Vec<u32>`).
    pub texture_free_capacity_bytes: usize,
    /// Allocated texture slots (`meta.len()`); slot 0 is the reserved
    /// fallback texture.
    pub texture_slots: usize,
    /// Texture slots currently holding metadata (includes fallback slot 0).
    pub texture_slots_occupied: usize,
    /// Recycled texture slots on the free list.
    pub texture_free_slots: usize,

    /// Text-run registry storage: `content` (`Vec<Option<Arc<str>>>`).
    pub text_run_content_capacity_bytes: usize,
    /// Text-run registry storage: `generations` (`Vec<u32>`).
    pub text_run_generations_capacity_bytes: usize,
    /// Text-run registry storage: `free` list (`Vec<u32>`).
    pub text_run_free_capacity_bytes: usize,
    /// Allocated text-run slots (`content.len()`).
    pub text_run_slots: usize,
    /// Run slots currently holding content, whether uniquely or jointly owned.
    pub text_run_slots_occupied: usize,
    /// Populated run slots whose `Arc<str>` has `strong_count > 1` at scan time.
    /// This counts references, not unique allocations or a particular owner.
    pub text_run_shared_references: usize,
    /// Recycled run slots on the free list.
    pub text_run_free_slots: usize,

    /// Per-reference sum of `Arc<str>` byte lengths across populated run
    /// slots: NOT deduplicated; `Arc` control blocks excluded.
    pub text_shared_ref_bytes: usize,

    /// Paint index element-storage capacity (`Vec<DrawRef>`).
    pub paint_index_capacity_bytes: usize,
    /// Number of elements currently in the paint index.
    pub paint_index_len: usize,
}

impl RenderWorld {
    pub fn new() -> Self {
        Self::default()
    }

    // -- resources ---------------------------------------------------------

    /// Registers texture metadata and returns the neutral handle. Payloads
    /// travel separately via [`TextureEvent::Upload`].
    pub fn create_texture(&mut self, meta: TextureMeta) -> crate::TextureHandle {
        self.textures.alloc(meta)
    }

    pub fn destroy_texture(&mut self, handle: crate::TextureHandle) -> bool {
        self.textures.free_handle(handle)
    }

    pub fn texture_meta(&self, handle: crate::TextureHandle) -> Option<&TextureMeta> {
        self.textures.meta(handle)
    }

    /// Allocates a text-run resource with initial content.
    pub fn create_text_run(&mut self, content: Arc<str>) -> TextRunHandle {
        self.text_runs.alloc(content)
    }

    pub fn set_text_run(&mut self, handle: TextRunHandle, content: Arc<str>) -> bool {
        self.text_runs.set(handle, content)
    }

    pub fn destroy_text_run(&mut self, handle: TextRunHandle) -> bool {
        self.text_runs.free_handle(handle)
    }

    pub fn text_run_content(&self, handle: TextRunHandle) -> Option<Arc<str>> {
        self.text_runs.content(handle)
    }

    /// Generation-checked lookup for consumers that retain unchanged runs.
    pub fn text_run_content_ref(&self, handle: TextRunHandle) -> Option<&Arc<str>> {
        self.text_runs.content_ref(handle)
    }

    // -- index-aware mutation interface -------------------------------------

    /// Creates a node in the spatial table. Does not register any drawables
    /// (drawables are instances attached via `set_panel`, `set_image`, `set_text`).
    pub fn create_node(&mut self, record: SpatialRecord) -> crate::RenderNodeId {
        self.nodes.create(record)
    }

    /// Updates a node's spatial record.
    ///
    /// Spatial updates (position, dimensions, bounds, visibility, output assignment)
    /// do not alter an entity's relative sort key (`PaintKey`) or spawn order.
    /// Therefore, this method never records paint-order changes.
    pub fn update_node(&mut self, id: crate::RenderNodeId, record: SpatialRecord) -> bool {
        self.nodes.update(id, record)
    }

    /// Removes a node from the spatial table and purges any attached instances,
    /// recording removals for any previously attached panel, image, or text.
    pub fn remove_node(&mut self, id: crate::RenderNodeId) -> bool {
        let had_panel = self.panels.get(id).is_some();
        let had_image = self.images.get(id).is_some();
        let had_text = self.texts.get(id).is_some();

        if had_panel {
            self.panels.remove(id);
            self.order_worklist
                .record_remove(DrawRef::new(id, DrawKind::Panel));
        }
        if had_image {
            self.images.remove(id);
            self.order_worklist
                .record_remove(DrawRef::new(id, DrawKind::Image));
        }
        if had_text {
            self.texts.remove(id);
            self.order_worklist
                .record_remove(DrawRef::new(id, DrawKind::Text));
        }

        self.nodes.remove(id)
    }

    /// Attaches or updates a panel instance on a live node.
    ///
    /// Generational bounds on `id` are verified. If the instance is new, an
    /// `Insert` mutation is recorded into `order_worklist`. If the instance
    /// already existed and its `paint_key` changed, a `Reposition` is recorded.
    /// If the `paint_key` is identical (style update only), no paint-order
    /// maintenance is recorded.
    pub fn set_panel(&mut self, id: crate::RenderNodeId, instance: PanelInstance) -> bool {
        if !self.nodes.is_live(id) {
            return false;
        }
        let old = self.panels.get(id).cloned();
        self.panels
            .ensure_generation(id.index, self.nodes.generation_at(id.index));
        let ok = self.panels.set(id, instance.clone());
        if ok {
            match old {
                None => {
                    self.order_worklist
                        .record_insert(DrawRef::new(id, DrawKind::Panel), instance.paint_key);
                }
                Some(prev) => {
                    if prev.paint_key != instance.paint_key {
                        self.order_worklist.record_reposition(
                            DrawRef::new(id, DrawKind::Panel),
                            prev.paint_key,
                            instance.paint_key,
                        );
                    }
                }
            }
        }
        ok
    }

    /// Removes a panel instance from a node, recording a `Remove` in `order_worklist`
    /// if an instance was present.
    pub fn remove_panel(&mut self, id: crate::RenderNodeId) -> bool {
        let had = self.panels.get(id).is_some();
        let ok = self.panels.remove(id);
        if ok && had {
            self.order_worklist
                .record_remove(DrawRef::new(id, DrawKind::Panel));
        }
        ok
    }

    /// Attaches or updates an image instance on a live node.
    ///
    /// Generational bounds on `id` are verified. If the instance is new, an
    /// `Insert` mutation is recorded into `order_worklist`. If the instance
    /// already existed and its `paint_key` changed, a `Reposition` is recorded.
    /// If the `paint_key` is identical (texture or resampling policy update only),
    /// no paint-order maintenance is recorded.
    pub fn set_image(&mut self, id: crate::RenderNodeId, instance: ImageInstance) -> bool {
        if !self.nodes.is_live(id) {
            return false;
        }
        let old = self.images.get(id).cloned();
        self.images
            .ensure_generation(id.index, self.nodes.generation_at(id.index));
        let ok = self.images.set(id, instance.clone());
        if ok {
            match old {
                None => {
                    self.order_worklist
                        .record_insert(DrawRef::new(id, DrawKind::Image), instance.paint_key);
                }
                Some(prev) => {
                    if prev.paint_key != instance.paint_key {
                        self.order_worklist.record_reposition(
                            DrawRef::new(id, DrawKind::Image),
                            prev.paint_key,
                            instance.paint_key,
                        );
                    }
                }
            }
        }
        ok
    }

    /// Removes an image instance from a node, recording a `Remove` in `order_worklist`
    /// if an instance was present.
    pub fn remove_image(&mut self, id: crate::RenderNodeId) -> bool {
        let had = self.images.get(id).is_some();
        let ok = self.images.remove(id);
        if ok && had {
            self.order_worklist
                .record_remove(DrawRef::new(id, DrawKind::Image));
        }
        ok
    }

    /// Attaches or updates a text instance on a live node.
    ///
    /// Generational bounds on `id` are verified. If the instance is new, an
    /// `Insert` mutation is recorded into `order_worklist`. If the instance
    /// already existed and its `paint_key` changed, a `Reposition` is recorded.
    /// If the `paint_key` is identical (style or text run handle update only),
    /// no paint-order maintenance is recorded.
    pub fn set_text(&mut self, id: crate::RenderNodeId, instance: TextInstance) -> bool {
        if !self.nodes.is_live(id) {
            return false;
        }
        let old = self.texts.get(id).cloned();
        self.texts
            .ensure_generation(id.index, self.nodes.generation_at(id.index));
        let ok = self.texts.set(id, instance.clone());
        if ok {
            match old {
                None => {
                    self.order_worklist
                        .record_insert(DrawRef::new(id, DrawKind::Text), instance.paint_key);
                }
                Some(prev) => {
                    if prev.paint_key != instance.paint_key {
                        self.order_worklist.record_reposition(
                            DrawRef::new(id, DrawKind::Text),
                            prev.paint_key,
                            instance.paint_key,
                        );
                    }
                }
            }
        }
        ok
    }

    /// Removes a text instance from a node, recording a `Remove` in `order_worklist`
    /// if an instance was present.
    pub fn remove_text(&mut self, id: crate::RenderNodeId) -> bool {
        let had = self.texts.get(id).is_some();
        let ok = self.texts.remove(id);
        if ok && had {
            self.order_worklist
                .record_remove(DrawRef::new(id, DrawKind::Text));
        }
        ok
    }

    /// Rebases creation orders across live nodes and marks the worklist for a bulk rebuild.
    pub fn rebase_creation_orders(
        &mut self,
        orders: &[(crate::RenderNodeId, u32)],
        next_order: u32,
    ) -> bool {
        let ok = self.nodes.rebase_creation_orders(orders, next_order);
        if ok {
            self.order_worklist.mark_needs_bulk_rebuild();
        }
        ok
    }

    /// Clears the paint-order change worklist.
    pub fn clear_order_worklist(&mut self) {
        self.order_worklist.clear();
    }

    /// Returns the producer-supplied [`PaintKey`] for the drawable referenced
    /// by `r`, or `None` if the node is dead or the instance is absent.
    pub fn paint_key_of(&self, r: DrawRef) -> Option<PaintKey> {
        if !self.nodes.is_live(r.node) {
            return None;
        }
        match r.kind {
            DrawKind::Panel => self.panels.get(r.node).map(|p| p.paint_key),
            DrawKind::Image => self.images.get(r.node).map(|i| i.paint_key),
            DrawKind::Text => self.texts.get(r.node).map(|t| t.paint_key),
        }
    }

    /// True when the referenced drawable instance exists on a live render node.
    pub fn is_drawable_live(&self, r: DrawRef) -> bool {
        Self::is_live_in(&self.nodes, &self.panels, &self.images, &self.texts, r)
    }

    #[inline]
    fn is_live_in(
        nodes: &NodeTable,
        panels: &PanelTable,
        images: &ImageTable,
        texts: &TextTable,
        r: DrawRef,
    ) -> bool {
        if !nodes.is_live(r.node) {
            return false;
        }
        match r.kind {
            DrawKind::Panel => panels.get(r.node).is_some(),
            DrawKind::Image => images.get(r.node).is_some(),
            DrawKind::Text => texts.get(r.node).is_some(),
        }
    }

    /// Total ordering comparator for [`DrawRef`]s, matching the exact ordering contract
    /// of [`Self::collect_paint_plan`] (`PaintKey` -> `RenderNodeId` -> `DrawKind`).
    pub fn compare_draw_refs(&self, a: DrawRef, b: DrawRef) -> std::cmp::Ordering {
        let key_a = self.paint_key_of(a);
        let key_b = self.paint_key_of(b);
        match (key_a, key_b) {
            (Some(ka), Some(kb)) => ka
                .cmp(&kb)
                .then_with(|| {
                    (a.node.index, a.node.generation)
                        .cmp(&(b.node.index, b.node.generation))
                })
                .then_with(|| (a.kind as u8).cmp(&(b.kind as u8))),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => (a.node.index, a.node.generation)
                .cmp(&(b.node.index, b.node.generation))
                .then_with(|| (a.kind as u8).cmp(&(b.kind as u8))),
        }
    }

    /// Fully rebuilds the persistent [`Self::paint_index`] from the live instance tables.
    ///
    /// Reusable scratch storage on `self` avoids heap allocation after initialization.
    /// Complexity: $O(N \log N)$ comparison sort in L1/L2 cache.
    pub fn rebuild_paint_index(&mut self) {
        self.scratch_sort.clear();
        for (index, _) in self.nodes.iter_occupied() {
            let id = crate::RenderNodeId {
                index,
                generation: self.nodes.generation_at(index),
            };
            if let Some(panel) = self.panels.get(id) {
                self.scratch_sort
                    .push((panel.paint_key, DrawRef::new(id, DrawKind::Panel)));
            }
            if let Some(image) = self.images.get(id) {
                self.scratch_sort
                    .push((image.paint_key, DrawRef::new(id, DrawKind::Image)));
            }
            if let Some(text) = self.texts.get(id) {
                self.scratch_sort
                    .push((text.paint_key, DrawRef::new(id, DrawKind::Text)));
            }
        }

        self.scratch_sort.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| {
                    (a.1.node.index, a.1.node.generation)
                        .cmp(&(b.1.node.index, b.1.node.generation))
                })
                .then_with(|| (a.1.kind as u8).cmp(&(b.1.kind as u8)))
        });

        self.paint_index.clear();
        self.paint_index
            .extend(self.scratch_sort.iter().map(|&(_, r)| r));
        self.order_worklist.needs_bulk_rebuild = false;
    }

    /// Reconciles [`Self::paint_index`] against pending mutations in [`Self::order_worklist`].
    ///
    /// Fast paths:
    /// - 0 changes recorded: $O(1)$ zero ordering work (pure position/matrix/style updates).
    /// - Pure removals: $O(N)$ single contiguous linear compaction (`retain`), zero sort.
    /// - Monotonic appends (e.g. ordered birth waves): $O(K)$ appends, zero sort.
    /// - Mass reordering or rebase flag: $O(N \log N)$ bulk rebuild fallback.
    pub fn sync_paint_index(&mut self) {
        if self.order_worklist.is_empty() {
            return;
        }

        if self.order_worklist.needs_bulk_rebuild || self.paint_index.is_empty() {
            self.rebuild_paint_index();
            self.order_worklist.clear();
            return;
        }

        let has_repositions = self
            .order_worklist
            .changes
            .iter()
            .any(|(_, act)| matches!(act, OrderChangeAction::Reposition { .. }));

        if !has_repositions {
            let has_inserts = self
                .order_worklist
                .changes
                .iter()
                .any(|(_, act)| matches!(act, OrderChangeAction::Insert { .. }));

            let (nodes, panels, images, texts) =
                (&self.nodes, &self.panels, &self.images, &self.texts);

            if !has_inserts {
                // Pure removals: linear compaction in O(N), 0 sort, 0 allocation.
                self.paint_index
                    .retain(|r| Self::is_live_in(nodes, panels, images, texts, *r));
                self.order_worklist.clear();
                return;
            }

            // Removals + Inserts (no Repositions):
            // Only scan `paint_index` to compact dead drawables when removals
            // actually occurred; pure monotonic appends run in O(Delta).
            let has_removals = self
                .order_worklist
                .changes
                .iter()
                .any(|(_, act)| matches!(act, OrderChangeAction::Remove));
            if has_removals {
                self.paint_index
                    .retain(|r| Self::is_live_in(nodes, panels, images, texts, *r));
            }

            // Test if all inserts are monotonic: >= last key in index, and mutually non-decreasing.
            let mut can_append_all = true;
            let mut last_key = self.paint_index.last().and_then(|&r| self.paint_key_of(r));
            let mut last_ref = self.paint_index.last().copied();

            for &(draw_ref, act) in &self.order_worklist.changes {
                let OrderChangeAction::Insert { key } = act else { continue };
                if !self.is_drawable_live(draw_ref) {
                    continue;
                }
                if let (Some(cur_last_key), Some(cur_last_ref)) = (last_key, last_ref) {
                    let order = key
                        .cmp(&cur_last_key)
                        .then_with(|| {
                            (draw_ref.node.index, draw_ref.node.generation)
                                .cmp(&(cur_last_ref.node.index, cur_last_ref.node.generation))
                        })
                        .then_with(|| (draw_ref.kind as u8).cmp(&(cur_last_ref.kind as u8)));
                    if order == std::cmp::Ordering::Less {
                        can_append_all = false;
                        break;
                    }
                }
                last_key = Some(key);
                last_ref = Some(draw_ref);
            }

            if can_append_all {
                for i in 0..self.order_worklist.changes.len() {
                    let (draw_ref, act) = self.order_worklist.changes[i];
                    if let OrderChangeAction::Insert { .. } = act
                        && self.is_drawable_live(draw_ref)
                    {
                        self.paint_index.push(draw_ref);
                    }
                }
                self.order_worklist.clear();
                return;
            }
        }

        // Bounded Incremental Path:
        // When the number of mutations is small (K <= MAX_INCREMENTAL_CHANGES)
        // and projected array shifting work is within budget (K * N <= MAX_INCREMENTAL_SHIFTS),
        // apply updates incrementally via binary search + bounded shift.
        const MAX_INCREMENTAL_CHANGES: usize = 32;
        const MAX_INCREMENTAL_SHIFTS: usize = 65_536;

        let k = self.order_worklist.changes.len();
        let n = self.paint_index.len();

        if k <= MAX_INCREMENTAL_CHANGES && k.saturating_mul(n) <= MAX_INCREMENTAL_SHIFTS {
            // First, process any removals or reposition-removals
            for i in 0..self.order_worklist.changes.len() {
                let (draw_ref, act) = self.order_worklist.changes[i];
                match act {
                    OrderChangeAction::Remove | OrderChangeAction::Reposition { .. } => {
                        if let Some(pos) = self.paint_index.iter().position(|&r| r == draw_ref) {
                            self.paint_index.remove(pos);
                        }
                    }
                    OrderChangeAction::Insert { .. } => {}
                }
            }

            // Next, insert new and repositioned drawables into their sorted positions
            for i in 0..self.order_worklist.changes.len() {
                let (draw_ref, act) = self.order_worklist.changes[i];
                match act {
                    OrderChangeAction::Insert { .. } | OrderChangeAction::Reposition { .. } => {
                        if self.is_drawable_live(draw_ref) && !self.paint_index.contains(&draw_ref) {
                            let pos = self.paint_index.partition_point(|&probe| {
                                self.compare_draw_refs(probe, draw_ref) == std::cmp::Ordering::Less
                            });
                            self.paint_index.insert(pos, draw_ref);
                        }
                    }
                    OrderChangeAction::Remove => {}
                }
            }

            self.order_worklist.clear();
            return;
        }

        // Mass reordering fallback: strictly O(N log N), never O(N^2)
        self.rebuild_paint_index();
        self.order_worklist.clear();
    }

    // -- mirror application -------------------------------------------------

    /// Applies a delta to THIS world (mirror usage). Removal is the final
    /// authority inside a delta within each category; category application
    /// order is nodes → instances → resources.
    ///
    /// Membership guards test each created/set id against its category's
    /// removal list through a borrowed, allocation-free index (binary search
    /// over the producer's ordered removal lists, linear scan for tiny or
    /// unsorted ones), so guard cost tracks `R + S` rather than `R*S`.
    pub fn apply_delta(&mut self, delta: &RenderDelta) {
        // Nodes: pre-grow to every referenced slot FIRST so removals bump
        // generations exactly like they did in the source table; then removals;
        // then creations adopt against post-removal state (same-delta
        // create+remove pairs skip — removal is final authority); then updates.
        let mut max_slot = 0usize;
        for &(id, _) in delta.nodes_created.iter().chain(&delta.nodes_updated) {
            max_slot = max_slot.max(id.index as usize);
        }
        for &id in &delta.nodes_removed {
            max_slot = max_slot.max(id.index as usize);
        }
        while self.nodes.entries_len() <= max_slot {
            self.nodes.push_empty_slot();
        }
        for &id in &delta.nodes_removed {
            let had_panel = self.panels.get(id).is_some();
            let had_image = self.images.get(id).is_some();
            let had_text = self.texts.get(id).is_some();
            if self.nodes.mirror_remove(id) {
                if had_panel {
                    self.order_worklist
                        .record_remove(DrawRef::new(id, DrawKind::Panel));
                }
                if had_image {
                    self.order_worklist
                        .record_remove(DrawRef::new(id, DrawKind::Image));
                }
                if had_text {
                    self.order_worklist
                        .record_remove(DrawRef::new(id, DrawKind::Text));
                }
            }
        }
        if !delta.nodes_created.is_empty() {
            // Classify the removal list once, then probe it per created id.
            // Not built at all when no created id would need to consult it.
            let removed = RemovalLookup::new(&delta.nodes_removed);
            let mut free_hint = self.nodes.free.len();
            for &(id, record) in &delta.nodes_created {
                if removed.contains(id) {
                    continue;
                }
                let slot = id.index as usize;
                while self.nodes.entries_len() <= slot {
                    self.nodes.push_empty_slot();
                }
                self.nodes.adopt(id, record, &mut free_hint);
            }
        }
        for &(id, record) in &delta.nodes_updated {
            self.nodes.update(id, record);
        }

        // Instances: sets guarded by node liveness and same-delta removals.
        // Each set first re-binds the table's stored slot generation to the
        // node table's authoritative generation, so adopted/recycled slots
        // accept the write while stale events are rejected by the gen-checked
        // set. Removals are the gen-checked final authority within a delta:
        // a late removal carrying a superseded generation cannot clobber an
        // instance written under the recreated node's new generation.
        if !delta.panels_set.is_empty() {
            let removed = RemovalLookup::new(&delta.panels_removed);
            for &(id, ref inst) in &delta.panels_set {
                if !removed.contains(id) && self.nodes.is_live(id) {
                    self.set_panel(id, inst.clone());
                }
            }
        }
        for &id in &delta.panels_removed {
            self.remove_panel(id);
        }

        if !delta.images_set.is_empty() {
            let removed = RemovalLookup::new(&delta.images_removed);
            for &(id, ref inst) in &delta.images_set {
                if !removed.contains(id) && self.nodes.is_live(id) {
                    self.set_image(id, inst.clone());
                }
            }
        }
        for &id in &delta.images_removed {
            self.remove_image(id);
        }

        if !delta.texts_set.is_empty() {
            let removed = RemovalLookup::new(&delta.texts_removed);
            for &(id, ref inst) in &delta.texts_set {
                if !removed.contains(id) && self.nodes.is_live(id) {
                    self.set_text(id, inst.clone());
                }
            }
        }
        for &id in &delta.texts_removed {
            self.remove_text(id);
        }

        // Resources: metadata + identity live here; upload payloads are
        // consumed by the receiving mirror's own storage (core never stores
        // pixels). Events apply in listed (producer-causal) order:
        // - Upload on a live same-generation handle asserts metadata
        //   agreement (drift = any-field difference incl. format) and then
        //   overwrites mirror-falls-in-with-source; unknown/stale-dead
        //   handles adopt identity at the exact index/generation.
        // - UploadRegion never materializes identity; metadata is untouched.
        // - Remove frees and bumps (existing behavior).
        for event in &delta.textures {
            match *event {
                TextureEvent::Upload {
                    texture,
                    format,
                    width,
                    height,
                    opaque,
                    ..
                } => {
                    let incoming = TextureMeta {
                        format,
                        width,
                        height,
                        opaque,
                    };
                    if let Some(existing) = self.textures.meta(texture) {
                        debug_assert_eq!(
                            existing, &incoming,
                            "texture metadata drift on upload for live same-generation handle"
                        );
                    }
                    self.textures.adopt_texture_exact(texture, incoming);
                }
                TextureEvent::UploadNv12 {
                    texture,
                    width,
                    height,
                    ..
                } => {
                    // USER-APPROVED ABI AMENDMENT (R4C-A): mirror-side metadata
                    // adoption mirrors Upload exactly. NV12 carries no alpha
                    // channel, so `opaque` is statically true (not event-borne).
                    let incoming = TextureMeta {
                        format: crate::TextureFormat::Nv12,
                        width,
                        height,
                        opaque: true,
                    };
                    if let Some(existing) = self.textures.meta(texture) {
                        debug_assert_eq!(
                            existing, &incoming,
                            "texture metadata drift on NV12 upload for live same-generation handle"
                        );
                    }
                    self.textures.adopt_texture_exact(texture, incoming);
                }
                TextureEvent::UploadRegion { texture, .. } => {
                    debug_assert!(
                        self.textures.meta(texture).is_some(),
                        "upload region for unknown/stale texture cannot materialize identity"
                    );
                }
                TextureEvent::Remove(h) => {
                    self.textures.free_handle(h);
                }
            }
        }

        for event in &delta.text_runs {
            match *event {
                TextRunEvent::Set { run, ref content } => {
                    // Live same-generation runs swap content; unknown/dead
                    // handles adopt the exact identity (creation-by-delta).
                    if !self.text_runs.set(run, content.clone()) {
                        self.text_runs.adopt_text_run_exact(run, content.clone());
                    }
                }
                TextRunEvent::Free(h) => {
                    self.text_runs.free_handle(h);
                }
            }
        }

        self.sync_paint_index();
    }

    /// Painter-order plan sorted ascending by each instance's producer-set
    /// [`PaintKey`], filtered by visibility. Render-core owns no layer
    /// semantics; producers encode any class ordering in the keys themselves.
    ///
    /// Total determinism: entries are ordered by `(paint_key, node_id)`, so
    /// even a producer bug emitting duplicate keys yields a stable order.
    /// Debug builds additionally assert key uniqueness — alpha blending is
    /// order-sensitive and requires globally unique producer keys.
    pub fn collect_paint_plan(&self) -> Vec<(PaintKey, PaintSlot<'_>)> {
        const fn paint_slot_node_id(slot: &PaintSlot<'_>) -> crate::RenderNodeId {
            match slot {
                PaintSlot::Panel(_, id) | PaintSlot::Image(_, id) | PaintSlot::Text(_, id) => *id,
            }
        }

        let mut plan = Vec::new();
        for (index, record) in self.nodes.iter_occupied() {
            if !record.visible {
                continue;
            }
            let id = crate::RenderNodeId {
                index,
                generation: self.nodes.generation_at(index),
            };
            if let Some(inst) = self.panels.get(id) {
                plan.push((inst.paint_key, PaintSlot::Panel(inst, id)));
            }
            if let Some(inst) = self.images.get(id) {
                plan.push((inst.paint_key, PaintSlot::Image(inst, id)));
            }
            if let Some(inst) = self.texts.get(id) {
                plan.push((inst.paint_key, PaintSlot::Text(inst, id)));
            }
        }
        debug_assert!(
            {
                let mut keys: Vec<PaintKey> = plan.iter().map(|&(key, _)| key).collect();
                keys.sort_unstable();
                keys.dedup();
                keys.len() == plan.len()
            },
            "duplicate PaintKeys among planned entries: alpha blending requires \
             globally unique producer keys"
        );
        plan.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| {
                let (ia, ib) = (paint_slot_node_id(&a.1), paint_slot_node_id(&b.1));
                (ia.index, ia.generation).cmp(&(ib.index, ib.generation))
            })
        });
        plan
    }

    /// [`Self::collect_paint_plan`] filtered to one render output (R4C-A2 1b
    /// ABI amendment): nodes whose [`OutputSelector`] does not target
    /// `output` are excluded at RENDER time only. The unfiltered
    /// `collect_paint_plan` remains the complete world truth (mirrors sync
    /// everything; diagnostics/tests compare whole worlds); backends call
    /// THIS for a frame's draw walk.
    pub fn collect_paint_plan_for(
        &self,
        output: crate::RenderOutputId,
    ) -> Vec<(PaintKey, PaintSlot<'_>)> {
        const fn paint_slot_node_id(slot: &PaintSlot<'_>) -> crate::RenderNodeId {
            match slot {
                PaintSlot::Panel(_, id) | PaintSlot::Image(_, id) | PaintSlot::Text(_, id) => *id,
            }
        }

        let mut plan = Vec::new();
        for (index, record) in self.nodes.iter_occupied() {
            if !record.visible || !record.output.targets(output) {
                continue;
            }
            let id = crate::RenderNodeId {
                index,
                generation: self.nodes.generation_at(index),
            };
            if let Some(inst) = self.panels.get(id) {
                plan.push((inst.paint_key, PaintSlot::Panel(inst, id)));
            }
            if let Some(inst) = self.images.get(id) {
                plan.push((inst.paint_key, PaintSlot::Image(inst, id)));
            }
            if let Some(inst) = self.texts.get(id) {
                plan.push((inst.paint_key, PaintSlot::Text(inst, id)));
            }
        }
        debug_assert!(
            {
                let mut keys: Vec<PaintKey> = plan.iter().map(|&(key, _)| key).collect();
                keys.sort_unstable();
                keys.dedup();
                keys.len() == plan.len()
            },
            "duplicate PaintKeys among planned entries: alpha blending requires \
             globally unique producer keys"
        );
        plan.sort_unstable_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| {
                let (ia, ib) = (paint_slot_node_id(&a.1), paint_slot_node_id(&b.1));
                (ia.index, ia.generation).cmp(&(ib.index, ib.generation))
            })
        });
        plan
    }

    /// Zero-allocation borrowed iterator yielding live, visible drawables for
    /// `output` in deterministic painter order.
    ///
    /// Consumes the persistent CPU-side [`Self::paint_index`], bypassing
    /// per-frame vector allocations and re-sorting loops.
    pub fn iter_paint_plan_for(
        &self,
        output: crate::RenderOutputId,
    ) -> impl Iterator<Item = PaintSlot<'_>> {
        self.paint_index.iter().filter_map(move |draw_ref| {
            let record = self.nodes.get(draw_ref.node)?;
            if !record.visible || !record.output.targets(output) {
                return None;
            }
            match draw_ref.kind {
                DrawKind::Panel => self
                    .panels
                    .get(draw_ref.node)
                    .map(|p| PaintSlot::Panel(p, draw_ref.node)),
                DrawKind::Image => self
                    .images
                    .get(draw_ref.node)
                    .map(|i| PaintSlot::Image(i, draw_ref.node)),
                DrawKind::Text => self
                    .texts
                    .get(draw_ref.node)
                    .map(|t| PaintSlot::Text(t, draw_ref.node)),
            }
        })
    }

    // -- readonly diagnostics --------------------------------------------------

    /// Cold, quiescent-phase storage snapshot of this world's owned tables;
    /// see [`RenderWorldMemoryMetrics`] for the exact accounting rules.
    ///
    /// Read-only and allocation-free. One O(total allocated slots) walk for
    /// the occupied and payload counts; node liveness is the table's cached
    /// O(1) figure. Intended for tooling/inspection only — never per-frame,
    /// never from the render or clock path.
    pub fn memory_metrics(&self) -> RenderWorldMemoryMetrics {
        let panel_rows_populated = self.panels.slots.iter().flatten().count();
        let image_rows_populated = self.images.slots.iter().flatten().count();
        let text_rows_populated = self.texts.slots.iter().flatten().count();
        let texture_slots_occupied = self
            .textures
            .meta
            .iter()
            .filter(|slot| slot.is_some())
            .count();
        let mut text_run_slots_occupied = 0;
        let mut text_run_shared_references = 0;
        let mut text_shared_ref_bytes = 0;
        for content in self.text_runs.content.iter().flatten() {
            text_run_slots_occupied += 1;
            text_run_shared_references += usize::from(Arc::strong_count(content) > 1);
            text_shared_ref_bytes += content.len();
        }
        RenderWorldMemoryMetrics {
            node_entries_capacity_bytes: self.nodes.entries.capacity()
                * std::mem::size_of::<Option<SpatialRecord>>(),
            node_generations_capacity_bytes: self.nodes.generations.capacity()
                * std::mem::size_of::<u32>(),
            node_free_capacity_bytes: self.nodes.free.capacity() * std::mem::size_of::<u32>(),
            node_slots: self.nodes.entries.len(),
            node_live: self.nodes.live,
            node_free_slots: self.nodes.free.len(),

            panel_rows_capacity_bytes: self.panels.slots.capacity()
                * std::mem::size_of::<Option<PanelInstance>>()
                + self.panels.generations.capacity() * std::mem::size_of::<u32>()
                + self.panels.terminal_sealed.capacity() * std::mem::size_of::<u64>(),
            panel_rows: self.panels.slots.len(),
            panel_rows_populated,
            image_rows_capacity_bytes: self.images.slots.capacity()
                * std::mem::size_of::<Option<ImageInstance>>()
                + self.images.generations.capacity() * std::mem::size_of::<u32>()
                + self.images.terminal_sealed.capacity() * std::mem::size_of::<u64>(),
            image_rows: self.images.slots.len(),
            image_rows_populated,
            text_rows_capacity_bytes: self.texts.slots.capacity()
                * std::mem::size_of::<Option<TextInstance>>()
                + self.texts.generations.capacity() * std::mem::size_of::<u32>()
                + self.texts.terminal_sealed.capacity() * std::mem::size_of::<u64>(),
            text_rows: self.texts.slots.len(),
            text_rows_populated,

            texture_meta_capacity_bytes: self.textures.meta.capacity()
                * std::mem::size_of::<Option<TextureMeta>>(),
            texture_generations_capacity_bytes: self.textures.generations.capacity()
                * std::mem::size_of::<u32>(),
            texture_free_capacity_bytes: self.textures.free.capacity()
                * std::mem::size_of::<u32>(),
            texture_slots: self.textures.meta.len(),
            texture_slots_occupied,
            texture_free_slots: self.textures.free.len(),

            text_run_content_capacity_bytes: self.text_runs.content.capacity()
                * std::mem::size_of::<Option<Arc<str>>>(),
            text_run_generations_capacity_bytes: self.text_runs.generations.capacity()
                * std::mem::size_of::<u32>(),
            text_run_free_capacity_bytes: self.text_runs.free.capacity()
                * std::mem::size_of::<u32>(),
            text_run_slots: self.text_runs.content.len(),
            text_run_slots_occupied,
            text_run_shared_references,
            text_run_free_slots: self.text_runs.free.len(),
            text_shared_ref_bytes,
            paint_index_capacity_bytes: self.paint_index.capacity()
                * std::mem::size_of::<DrawRef>(),
            paint_index_len: self.paint_index.len(),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn spatial(x: f32) -> SpatialRecord {
        SpatialRecord {
            x,
            y: 0.0,
            w: 10,
            h: 10,
            bounds: Bounds {
                min_x: x,
                min_y: 0.0,
                max_x: x + 10.0,
                max_y: 10.0,
            },
            visible: true,
            spawn_order: 0,
            output: OutputSelector::All,
        }
    }

    #[test]
    fn stale_generation_is_rejected_not_aliased() {
        let mut t = NodeTable::new();
        let a = t.create(spatial(1.0));
        assert!(t.remove(a));
        let b = t.create(spatial(2.0));
        assert_eq!(a.index, b.index);
        assert_ne!(a.generation, b.generation);
        assert!(t.get(a).is_none());
        assert!(!t.remove(a));
    }

    #[test]
    fn node_adoption_matches_original_free_ledger_order() {
        let mut table = NodeTable::new();
        for _ in 0..64 {
            table.create(spatial(1.0));
        }
        for index in 0..64 {
            assert!(table.remove(rid(index, 0)));
        }
        // Independent baseline ledger: the old position + swap_remove rule.
        let mut expected: Vec<u32> = (0..64).collect();
        let capacity = table.free.capacity();
        let mut free_hint = table.free.len();
        for index in [63, 20, 62, 0, 61, 20] {
            if let Some(pos) = expected.iter().position(|&f| f == index) {
                expected.swap_remove(pos);
            }
            let id = rid(index, 1);
            let record = spatial(index as f32);
            table.adopt(id, record, &mut free_hint);
            assert_eq!(table.free, expected);
            assert_eq!(table.free.capacity(), capacity);
            assert_eq!(table.get(id), Some(&record));
            assert!(!table.is_live(rid(index, 0)));
            assert_eq!(table.live, 64 - expected.len());
        }
        // A new dead slot need not be in the free ledger; stale adoption
        // must leave both the ledger and the live record unchanged.
        table.push_empty_slot();
        table.adopt(rid(64, 0), spatial(64.0), &mut free_hint);
        table.adopt(rid(63, 0), spatial(999.0), &mut free_hint);
        assert_eq!(table.free, expected);
        assert_eq!(table.get(rid(63, 1)), Some(&spatial(63.0)));
        assert_eq!(table.get(rid(64, 0)), Some(&spatial(64.0)));
    }

    #[test]
    fn node_adoption_fresh_then_recycled_prefix_matches_old_ledger() {
        const N: u32 = 128;
        let mut table = NodeTable::new();
        for index in 0..N {
            assert_eq!(table.create(spatial(index as f32)), rid(index, 0));
        }
        for index in 0..N {
            assert!(table.remove(rid(index, 0)));
        }
        let mut expected: Vec<u32> = (0..N).collect();
        let mut free_hint = table.free.len();
        // First replacement is fresh: source births preceded its removals.
        // Mirror growth creates empty generation-zero slots, never free slots.
        for index in N..2 * N {
            table.push_empty_slot();
            table.adopt(rid(index, 0), spatial(index as f32), &mut free_hint);
            assert_eq!(free_hint, N as usize);
            assert_eq!(table.free, expected);
        }
        // The next removals append behind the prior free prefix. Recreated
        // source ids pop that prefix, not the end of the combined mirror list.
        for index in (N..2 * N).rev() {
            assert!(table.remove(rid(index, 0)));
            expected.push(index);
        }
        let capacity = table.free.capacity();
        free_hint = table.free.len();
        for index in (0..N).rev() {
            if index != N - 1 {
                // After the first search, every next candidate is the exact
                // preceding position: no full scan of the appended suffix.
                assert_eq!(table.free.get(free_hint - 1), Some(&index));
            }
            let pos = expected.iter().position(|&f| f == index).unwrap();
            expected.swap_remove(pos);
            let record = spatial(index as f32 + 0.5);
            table.adopt(rid(index, 1), record, &mut free_hint);
            assert_eq!(table.free, expected);
            assert_eq!(free_hint, pos);
            assert_eq!(table.free.capacity(), capacity);
            assert_eq!(table.get(rid(index, 1)), Some(&record));
            assert_eq!(table.get(rid(index, 0)), None);
        }
        assert_eq!(table.live, N as usize);
    }

    #[test]
    fn resource_adoption_matches_original_stable_retain_order() {
        let meta = TextureMeta {
            format: crate::TextureFormat::Bgra8UnormSrgb,
            width: 1,
            height: 1,
            opaque: true,
        };
        let mut textures = TextureSlots::default();
        let mut runs = TextRunTable::default();
        let content: Arc<str> = "shared resource ownership".into();
        for _ in 0..64 {
            textures.alloc(meta);
            // Each table row owns a shared reference, not a copied string.
            runs.alloc(Arc::clone(&content));
        }
        for index in 0..64 {
            assert!(textures.free_handle(crate::TextureHandle { index: index + 1, generation: 0 }));
            assert!(runs.free_handle(TextRunHandle { index, generation: 0 }));
        }
        assert_eq!(Arc::strong_count(&content), 1);
        let mut expected_textures: Vec<u32> = (1..=64).collect();
        let mut expected_runs: Vec<u32> = (0..64).collect();
        let capacities = (textures.free.capacity(), runs.free.capacity());
        for index in [63, 20, 62, 0, 61, 20] {
            // Independent old stable-retain oracle; covers last, interior,
            // first and already-live adoption, with exact ledger order.
            expected_textures.retain(|&f| f != index + 1);
            expected_runs.retain(|&f| f != index);
            let texture = crate::TextureHandle { index: index + 1, generation: 1 };
            let run = TextRunHandle { index, generation: 1 };
            textures.adopt_texture_exact(texture, meta);
            runs.adopt_text_run_exact(run, Arc::clone(&content));
            assert_eq!(textures.free, expected_textures);
            assert_eq!(runs.free, expected_runs);
            assert_eq!((textures.free.capacity(), runs.free.capacity()), capacities);
            assert_eq!(textures.meta(texture), Some(&meta));
            assert!(Arc::ptr_eq(runs.content[index as usize].as_ref().unwrap(), &content));
            assert_eq!(textures.generations[index as usize + 1], 1);
            assert_eq!(runs.generations[index as usize], 1);
            assert_eq!(Arc::strong_count(&content), 1 + 64 - expected_runs.len());
        }
        textures.adopt_texture_exact(crate::TextureHandle { index: 100, generation: 5 }, meta);
        runs.adopt_text_run_exact(TextRunHandle { index: 100, generation: 5 }, Arc::clone(&content));
        assert_eq!(textures.free, expected_textures);
        assert_eq!(runs.free, expected_runs);
        assert!(textures.meta(crate::TextureHandle { index: 0, generation: 0 }).is_some());
    }

    /// Message carried by a caught `NodeTable::create` refusal panic.
    fn create_refusal_message(refusal: Result<(), Box<dyn std::any::Any + Send>>) -> String {
        let payload = refusal.expect_err("create must refuse, not succeed");
        if let Some(message) = payload.downcast_ref::<&str>() {
            message.to_string()
        } else if let Some(message) = payload.downcast_ref::<String>() {
            message.clone()
        } else {
            String::from("<non-string panic payload>")
        }
    }

    /// Live entry + exhausted counter: `create` must refuse BEFORE any
    /// mutation — no free-list pop (a free slot is available on purpose),
    /// no Vec growth, no record/generation change, counter untouched. The
    /// explicit panic is the refusal itself, so release builds cannot wrap.
    #[test]
    fn create_refuses_order_exhaustion_before_any_mutation() {
        let mut t = NodeTable::new();
        let a = t.create(spatial(1.0));
        let b = t.create(spatial(2.0));
        assert!(t.remove(b));
        t.next_spawn_order = u32::MAX;

        // Copy snapshots for the before/after oracle (test-only; production
        // code never clones).
        let entries_before: Vec<Option<SpatialRecord>> = t.entries.clone();
        let generations_before = t.generations.clone();
        let free_before = t.free.clone();
        let live_before = t.live;
        let record_a_before = *t.get(a).unwrap();

        let refusal = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            t.create(spatial(3.0));
        }));
        let message = create_refusal_message(refusal);
        assert!(message.contains("creation-order"), "unexpected panic payload: {message}");

        // Identical state on every axis: nothing was consumed or mutated.
        assert_eq!(t.entries, entries_before);
        assert_eq!(t.generations, generations_before);
        assert_eq!(t.free, free_before, "refusal must not pop the free list");
        assert_eq!(t.live, live_before);
        assert_eq!(t.next_spawn_order, u32::MAX);
        assert_eq!(t.get(a), Some(&record_a_before));

        // Emptying the table lets the same fixture recover: fresh order
        // space, recycled free slots at correct generations, and the next
        // ordinary create continues at order 1.
        assert!(t.remove(a));
        let c = t.create(spatial(4.0));
        assert_eq!(c.index, 0);
        assert_eq!(c.generation, 1);
        assert_eq!(t.get(c), Some(&spatial(4.0)));
        assert_eq!(t.next_spawn_order, 1);
        let d = t.create(spatial(5.0));
        assert_eq!(d.index, 1);
        assert_eq!(d.generation, 1);
        assert_eq!(t.get(d).unwrap().spawn_order, 1);
        assert_eq!(t.next_spawn_order, 2);
        assert_eq!(t.live, 2);
    }

    /// All nodes removed + exhausted counter: an empty table restarts the
    /// order space at 0. The returned id is the exact recycled slot at its
    /// exact (full) generation, and every other slot keeps its generation,
    /// dead state, and free-list membership untouched.
    #[test]
    fn create_after_full_removal_restarts_order_space() {
        let mut t = NodeTable::new();
        let a = t.create(spatial(1.0));
        let b = t.create(spatial(2.0));
        let c = t.create(spatial(3.0));
        assert!(t.remove(a));
        assert!(t.remove(b));
        assert!(t.remove(c));
        assert!(t.is_empty());
        t.next_spawn_order = u32::MAX;

        let generations_before = t.generations.clone();

        let d = t.create(spatial(4.0));
        assert_eq!(t.get(d), Some(&spatial(4.0)), "fresh order 0, record intact");
        assert_eq!(t.next_spawn_order, 1);
        assert_eq!(t.live, 1);
        // Exact recycled identity: the free-list tail slot at its exact
        // (post-removal-bump) generation — never a fabricated zero.
        assert_eq!(
            d,
            crate::RenderNodeId {
                index: 2,
                generation: 1
            }
        );
        assert!(t.is_live(d));
        // Only the popped slot changed: every other slot keeps its exact
        // generation, dead state, and free-list membership.
        assert_eq!(t.generations, generations_before);
        assert_eq!(t.free, vec![0, 1]);
        assert!(t.entries[0].is_none());
        assert!(t.entries[1].is_none());
    }

    /// Near-terminal counter: u32::MAX - 1 is still assignable (the counter
    /// then holds the MAX sentinel); the next create with live nodes refuses
    /// BEFORE Vec growth, profile-independently — checked arithmetic, never
    /// a release wrap, and the cold refusal is a single bounded emptiness
    /// scan, not a counter-value loop.
    #[test]
    fn create_at_terminal_counter_assigns_last_order_then_refuses() {
        let mut t = NodeTable::new();
        let a = t.create(spatial(1.0));
        t.next_spawn_order = u32::MAX - 1;
        let b = t.create(spatial(2.0));
        assert_eq!(t.get(b).unwrap().spawn_order, u32::MAX - 1);
        assert_eq!(t.next_spawn_order, u32::MAX);

        // The free list is empty here, so the refused create would have
        // taken the Vec-growth path: refusal must precede growth.
        let slots_before = t.entries.len();
        let entries_before: Vec<Option<SpatialRecord>> = t.entries.clone();
        let generations_before = t.generations.clone();

        let refusal = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            t.create(spatial(3.0));
        }));
        let message = create_refusal_message(refusal);
        assert!(message.contains("creation-order"), "unexpected panic payload: {message}");

        assert_eq!(t.entries.len(), slots_before, "refusal must precede growth");
        assert_eq!(t.entries, entries_before);
        assert_eq!(t.generations, generations_before);
        assert!(t.free.is_empty());
        assert_eq!(t.live, 2);
        assert_eq!(t.next_spawn_order, u32::MAX);
        // Both live identities survive the refusal untouched.
        assert!(t.is_live(a));
        assert!(t.is_live(b));
        assert_eq!(t.get(b).unwrap().spawn_order, u32::MAX - 1);
    }

    // -- creation-order encapsulation --------------------------------------

    /// Whole-table equality for the rebase refusal oracles: a refused plan must
    /// leave every field bit-identical. Field-by-field because `NodeTable`
    /// deliberately has no `PartialEq` (deriving one would widen the public
    /// surface for a test).
    fn assert_node_table_identical(actual: &NodeTable, expected: &NodeTable) {
        assert_eq!(actual.entries, expected.entries, "entries diverged");
        assert_eq!(actual.generations, expected.generations, "generations diverged");
        assert_eq!(actual.free, expected.free, "free ledger diverged");
        assert_eq!(actual.live, expected.live, "live count diverged");
        assert_eq!(actual.next_spawn_order, expected.next_spawn_order, "counter diverged");
    }

    /// `collect_creation_orders` clears its output and reports every LIVE node
    /// at its CURRENT generation in ascending slot order after a slot has been
    /// recycled, leaving the plan's own order values untouched.
    #[test]
    fn collect_creation_orders_reports_live_ids_ascending_after_reuse() {
        let mut t = NodeTable::new();
        let a = t.create(spatial(1.0)); // slot 0, order 0
        let b = t.create(spatial(2.0)); // slot 1, order 1
        let c = t.create(spatial(3.0)); // slot 2, order 2
        assert!(t.remove(b));
        let d = t.create(spatial(4.0)); // slot 1 again at generation 1, order 3
        assert_eq!(d.index, b.index);
        assert_eq!(d.generation, b.generation + 1);

        // Stale scratch content must be discarded, not appended to.
        let mut out = vec![(d, 99)];
        t.collect_creation_orders(&mut out);
        assert_eq!(out, vec![(a, 0), (d, 3), (c, 2)]);

        // The retired identity of the recycled slot never reappears, and a node
        // created afterwards joins the plan.
        let e = t.create(spatial(5.0)); // grows to slot 3, order 4
        t.collect_creation_orders(&mut out);
        assert_eq!(out, vec![(a, 0), (d, 3), (c, 2), (e, 4)]);
        assert!(!out.iter().any(|&(id, _)| id == b));
    }

    /// Headroom is the remaining assignable order space: `u32::MAX` minus the
    /// counter, zero exactly on the exhaustion sentinel.
    #[test]
    fn creation_order_headroom_tracks_remaining_order_space() {
        let mut t = NodeTable::new();
        assert_eq!(t.creation_order_headroom(), u32::MAX as usize);

        let _ = t.create(spatial(1.0)); // counter -> 1
        assert_eq!(t.creation_order_headroom(), u32::MAX as usize - 1);

        t.next_spawn_order = u32::MAX - 2;
        assert_eq!(t.creation_order_headroom(), 2);
        let b = t.create(spatial(2.0));
        assert_eq!(t.get(b).unwrap().spawn_order, u32::MAX - 2);
        assert_eq!(t.creation_order_headroom(), 1);

        t.next_spawn_order = u32::MAX;
        assert_eq!(t.creation_order_headroom(), 0, "sentinel: exhausted");
    }

    /// A valid rebase rewrites ONLY `spawn_order` — identities, generations,
    /// the free ledger, `live`, and every other record field survive verbatim —
    /// and leaves the counter continuing exactly at `next`.
    #[test]
    fn rebase_creation_orders_rewrites_only_orders_and_continues_counter() {
        let mut t = NodeTable::new();
        let a = t.create(spatial(1.0)); // slot 0, generation 0, order 0
        let b = t.create(spatial(2.0)); // slot 1, generation 0, order 1
        let c = t.create(spatial(3.0)); // slot 2, generation 0, order 2
        assert!(t.remove(b)); // slot 1 free-listed at generation 1
        let d = t.create(spatial(4.0)); // slot 1 again at generation 1, order 3
        assert!(t.update(c, spatial(33.0))); // payload replaced, order preserved

        // Independence copy of the pre-rebase table, overwritten ONLY at the
        // three planned orders: the post-rebase table must match it exactly.
        let mut expected = t.entries.clone();
        expected[a.index as usize].as_mut().unwrap().spawn_order = 10;
        expected[c.index as usize].as_mut().unwrap().spawn_order = 20;
        expected[d.index as usize].as_mut().unwrap().spawn_order = 30;
        let generations_before = t.generations.clone();
        let free_before = t.free.clone();

        // Plan listed in ascending OLD order: a(0), c(2), d(3).
        assert!(t.rebase_creation_orders(&[(a, 10), (c, 20), (d, 30)], 31));

        assert_eq!(t.entries, expected, "only the planned orders may change");
        assert_eq!(t.generations, generations_before);
        assert_eq!(t.free, free_before);
        assert_eq!(t.live, 3);
        // The pre-rebase `update` payload survived the rebase verbatim (the
        // whole-table comparison above covers every other field).
        assert_eq!(t.get(c).unwrap().x, 33.0);

        // Counter continuation: the next ordinary create takes exactly `next`
        // and grows past the now-empty free ledger.
        let e = t.create(spatial(5.0));
        assert_eq!(e.index, 3);
        assert_eq!(t.get(e).unwrap().spawn_order, 31);
        assert_eq!(t.next_spawn_order, 32);
        assert_eq!(t.live, 4);
    }

    /// `next == u32::MAX` is the legal exhaustion sentinel: it is accepted as
    /// the new counter while every assigned order stays strictly below it.
    #[test]
    fn rebase_creation_orders_accepts_max_counter_sentinel() {
        let mut t = NodeTable::new();
        let a = t.create(spatial(1.0)); // order 0
        let b = t.create(spatial(2.0)); // order 1

        assert!(t.rebase_creation_orders(&[(a, 0), (b, u32::MAX - 1)], u32::MAX));
        assert_eq!(t.get(a).unwrap().spawn_order, 0);
        assert_eq!(t.get(b).unwrap().spawn_order, u32::MAX - 1);
        assert_eq!(t.next_spawn_order, u32::MAX);
        assert_eq!(t.creation_order_headroom(), 0);
    }

    /// An empty plan is valid only on an empty table, where it is exactly the
    /// order-space reset; a live table refuses it without touching anything.
    #[test]
    fn rebase_creation_orders_accepts_empty_plan_only_on_empty_table() {
        let mut t = NodeTable::new();
        assert!(t.rebase_creation_orders(&[], 0));
        assert_eq!(t.next_spawn_order, 0);
        assert_eq!(t.creation_order_headroom(), u32::MAX as usize);

        let a = t.create(spatial(1.0)); // order 0
        let before = t.clone();
        assert!(!t.rebase_creation_orders(&[], u32::MAX));
        assert_node_table_identical(&t, &before);
        assert!(t.is_live(a));
    }

    /// The `u32::MAX` sentinel is a ceiling, never an assignable order: a plan
    /// that names it is refused.
    #[test]
    fn rebase_creation_orders_never_assigns_the_max_sentinel() {
        let mut t = NodeTable::new();
        let a = t.create(spatial(1.0)); // order 0
        let b = t.create(spatial(2.0)); // order 1

        let before = t.clone();
        assert!(!t.rebase_creation_orders(&[(a, 0), (b, u32::MAX)], u32::MAX));
        assert_node_table_identical(&t, &before);
    }

    /// Every rejection mode is atomic: the whole plan is validated before any
    /// write, so a refused rebase leaves the table bit-identical (records,
    /// generations, free ledger, live count, counter). All cases run against
    /// the same fixture, so a leak from an earlier refusal would surface later.
    #[test]
    fn rebase_creation_orders_refusals_are_atomic() {
        let mut t = NodeTable::new();
        let a = t.create(spatial(1.0)); // slot 0, generation 0, order 0
        let b = t.create(spatial(2.0)); // slot 1, generation 0, order 1
        let c = t.create(spatial(3.0)); // slot 2, generation 0, order 2
        assert!(t.remove(b));
        let d = t.create(spatial(4.0)); // slot 1 again at generation 1, order 3
        assert_eq!(t.live, 3);
        let stale = b; // the retired generation 0 of the recycled slot 1
        let plan_ok = [(a, 10u32), (c, 20), (d, 30)];
        let mut plan_too_many = plan_ok.to_vec();
        plan_too_many.push((d, 40));

        let refusals: Vec<(&str, Vec<(crate::RenderNodeId, u32)>, u32)> = vec![
            // Count: the plan must cover exactly the live set.
            ("too few / missing node", plan_ok[..2].to_vec(), 31),
            ("too many", plan_too_many, 41),
            ("empty plan on a live table", Vec::new(), 31),
            // Stale identity: the retired generation of a recycled slot.
            ("stale id", vec![(a, 10), (c, 20), (stale, 30)], 31),
            // Duplicate id — caught by the strict OLD ascent.
            ("duplicate id", vec![(a, 10), (a, 20), (d, 30)], 31),
            // OLD orders must ascend along the plan.
            ("old not ascending", vec![(c, 10), (a, 20), (d, 30)], 31),
            // NEW orders must ascend along the plan.
            ("new not ascending", vec![(a, 20), (c, 10), (d, 30)], 31),
            ("new equal", vec![(a, 10), (c, 10), (d, 30)], 31),
            // `next` must stay strictly above every new order.
            ("insufficient next", plan_ok.to_vec(), 30),
            ("zero next", plan_ok.to_vec(), 0),
        ];

        let before = t.clone();
        for (case, plan, next) in refusals {
            assert!(!t.rebase_creation_orders(&plan, next), "case '{case}' must be refused");
            assert_node_table_identical(&t, &before);
        }

        // No refusal leaked: the same fixture still accepts the valid plan and
        // writes every order in it.
        assert!(t.rebase_creation_orders(&plan_ok, 31));
        assert_eq!(t.get(a).unwrap().spawn_order, 10);
        assert_eq!(t.get(c).unwrap().spawn_order, 20);
        assert_eq!(t.get(d).unwrap().spawn_order, 30);
        assert_eq!(t.next_spawn_order, 31);
    }

    #[test]
    fn sequential_deltas_keep_mirror_identical_to_truth() {
        let mut truth = RenderWorld::new();
        let mut delta = RenderDelta::default();

        let a = truth.nodes.create(spatial(1.0));
        delta
            .nodes_created
            .push((a, truth.nodes.get(a).unwrap().clone()));
        let b = truth.nodes.create(spatial(2.0));
        delta
            .nodes_created
            .push((b, truth.nodes.get(b).unwrap().clone()));
        truth
            .panels
            .ensure_generation(b.index, truth.nodes.generation_at(b.index));
        truth.panels.set(
            b,
            PanelInstance {
                style: PanelStyle {
                    radius: 4.0,
                    top_color: [0.; 4],
                    bottom_color: [0.; 4],
                    state: crate::VisualState::Unfocused,
                    border_top_sides: None,
                    border_bottom: None,
                },
                paint_key: PaintKey { order: 1, layer: 0 },
            },
        );
        delta
            .panels_set
            .push((b, truth.panels.get(b).unwrap().clone()));
        assert!(truth.nodes.remove(a));
        delta.nodes_removed.push(a);
        let c = truth.nodes.create(spatial(3.0));
        delta
            .nodes_created
            .push((c, truth.nodes.get(c).unwrap().clone()));

        let mut mirror = RenderWorld::new();
        mirror.apply_delta(&delta);
        assert_eq!(
            mirror.collect_paint_plan().len(),
            truth.collect_paint_plan().len()
        );
        for (key, slot) in truth.collect_paint_plan() {
            let id = match slot {
                PaintSlot::Panel(_, id) | PaintSlot::Image(_, id) | PaintSlot::Text(_, id) => id,
            };
            let m = mirror.nodes.get(id);
            let t = truth.nodes.get(id);
            assert_eq!(
                m.map(|r| (r.x, r.w, r.spawn_order)),
                t.map(|r| (r.x, r.w, r.spawn_order)),
                "node divergence at order {} layer {}: id={id:?}",
                key.order,
                key.layer
            );
        }
        // Full-table comparison catches silent slot drift beyond paint plan.
        for i in 0..truth.nodes.entries_len() {
            let id = crate::RenderNodeId {
                index: i as u32,
                generation: truth.nodes.generation_at(i as u32),
            };
            assert_eq!(
                mirror.nodes.get(id).map(|r| (r.x, r.spawn_order)),
                truth.nodes.get(id).map(|r| (r.x, r.spawn_order)),
                "slot {i} diverged: mirror={:?} truth={:?}",
                mirror.nodes.get(id),
                truth.nodes.get(id)
            );
            assert_eq!(
                mirror.panels.get(id).is_some(),
                truth.panels.get(id).is_some(),
                "panel presence diverged at slot {i}"
            );
        }
    }

    #[test]
    fn empty_delta_is_noop_and_reports_empty() {
        let mut world = RenderWorld::new();
        let _ = world.nodes.create(spatial(0.0));
        let before = world.clone();
        let delta = RenderDelta::default();
        assert!(delta.is_empty());
        world.apply_delta(&delta);
        assert_eq!(world.nodes.len(), before.nodes.len());
    }

    #[test]
    fn paint_plan_sorts_by_instance_keys_not_taxonomy() {
        let mut world = RenderWorld::new();
        let n0 = world.nodes.create(spatial(0.0));
        let n1 = world.nodes.create(spatial(5.0));
        // Out-of-taxonomy keys on purpose: the image carries a LOWER layer
        // than the panel. Legacy constants would draw panel first; core must
        // draw whatever the producer-provided keys say.
        world
            .images
            .ensure_generation(n0.index, world.nodes.generation_at(n0.index));
        world.images.set(
            n0,
            ImageInstance {
                texture: crate::TextureHandle {
                    index: 0,
                    generation: 0,
                },
                resampling: crate::ImageResampling::default(),
                paint_key: PaintKey { order: 0, layer: 1 },
            },
        );
        world
            .panels
            .ensure_generation(n1.index, world.nodes.generation_at(n1.index));
        world.panels.set(
            n1,
            PanelInstance {
                style: PanelStyle {
                    radius: 0.0,
                    top_color: [0.; 4],
                    bottom_color: [0.; 4],
                    state: crate::VisualState::Unfocused,
                    border_top_sides: None,
                    border_bottom: None,
                },
                paint_key: PaintKey { order: 0, layer: 5 },
            },
        );
        world
            .texts
            .ensure_generation(n1.index, world.nodes.generation_at(n1.index));
        world.texts.set(
            n1,
            TextInstance {
                run: TextRunHandle {
                    index: 0,
                    generation: 0,
                },
                style: TextStyle {
                    font_size: 12.0,
                    color: [255; 4],
                    alignment: crate::TextAlign::Left,
                },
                paint_key: PaintKey { order: 0, layer: 9 },
            },
        );

        let plan = world.collect_paint_plan();
        let kinds: Vec<(&str, PaintKey)> = plan
            .iter()
            .map(|(key, slot)| match slot {
                PaintSlot::Image(..) => ("image", *key),
                PaintSlot::Panel(..) => ("panel", *key),
                PaintSlot::Text(..) => ("text", *key),
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("image", PaintKey { order: 0, layer: 1 }),
                ("panel", PaintKey { order: 0, layer: 5 }),
                ("text", PaintKey { order: 0, layer: 9 }),
            ],
            "equal-order instances sort purely by provided layers: image < panel"
        );
    }

    #[test]
    fn upload_region_round_trips_without_metadata_change() {
        let mut world = RenderWorld::new();
        let meta = TextureMeta {
            format: crate::TextureFormat::Bgra8UnormSrgb,
            width: 4,
            height: 2,
            opaque: false,
        };
        let handle = world.create_texture(meta);

        let mut delta = RenderDelta::default();
        delta.textures.push(TextureEvent::UploadRegion {
            texture: handle,
            format: crate::TextureFormat::Bgra8UnormSrgb,
            region: TextureRegion {
                x: 1,
                y: 1,
                width: 2,
                height: 1,
            },
            // Region pixel count (2) times bytes-per-pixel (4).
            data: vec![0; 8],
        });
        world.apply_delta(&delta);

        assert_eq!(world.texture_meta(handle), Some(&meta));
        // Slot identity survived the payload event: same-generation free only
        // succeeds when no removal/generation bump happened.
        assert!(world.destroy_texture(handle));
    }

    /// User KAT: an instance written under a node's CURRENT generation must
    /// survive a late/stale removal event carrying the superseded generation.
    #[test]
    fn stale_late_instance_removal_spares_recreated_node_image() {
        let mut truth = RenderWorld::new();
        let mut journal: Vec<RenderDelta> = Vec::new();

        // Four nodes occupy slots 0..=3.
        let mut ids = Vec::new();
        for x in 0..4u32 {
            let id = truth.nodes.create(spatial(x as f32));
            ids.push(id);
            let mut d = RenderDelta::default();
            d.nodes_created
                .push((id, truth.nodes.get(id).unwrap().clone()));
            journal.push(d);
        }
        // Cycle slot 3 through seven removals so it comes back at generation 7.
        for cycle in 0..7u32 {
            let dead = ids[3];
            assert!(truth.nodes.remove(dead));
            let reborn = truth.nodes.create(spatial(cycle as f32));
            assert_eq!(reborn.index, 3);
            let mut d = RenderDelta::default();
            d.nodes_removed.push(dead);
            d.nodes_created
                .push((reborn, truth.nodes.get(reborn).unwrap().clone()));
            journal.push(d);
            ids[3] = reborn;
        }
        let n3 = ids[3];
        assert_eq!(
            n3,
            crate::RenderNodeId {
                index: 3,
                generation: 7
            }
        );

        // The gen-7 node carries an image; then the image is removed, the
        // node dies and is recreated at generation 8 with a fresh image.
        truth
            .images
            .ensure_generation(n3.index, truth.nodes.generation_at(n3.index));
        let img_a = ImageInstance {
            texture: crate::TextureHandle {
                index: 0,
                generation: 0,
            },
            resampling: crate::ImageResampling::default(),
            paint_key: PaintKey { order: 1, layer: 1 },
        };
        assert!(truth.images.set(n3, img_a.clone()));
        let mut d = RenderDelta::default();
        d.images_set.push((n3, img_a));
        journal.push(d);

        assert!(truth.images.remove(n3));
        assert!(truth.nodes.remove(n3));
        let n3b = truth.nodes.create(spatial(9.0));
        assert_eq!(
            n3b,
            crate::RenderNodeId {
                index: 3,
                generation: 8
            }
        );
        truth
            .images
            .ensure_generation(n3b.index, truth.nodes.generation_at(n3b.index));
        let img_b = ImageInstance {
            texture: crate::TextureHandle {
                index: 0,
                generation: 0,
            },
            resampling: crate::ImageResampling::default(),
            paint_key: PaintKey { order: 2, layer: 1 },
        };
        assert!(truth.images.set(n3b, img_b.clone()));
        let mut d = RenderDelta::default();
        d.images_removed.push(n3);
        d.nodes_removed.push(n3);
        d.nodes_created
            .push((n3b, truth.nodes.get(n3b).unwrap().clone()));
        d.images_set.push((n3b, img_b.clone()));
        journal.push(d);

        let mut mirror = RenderWorld::new();
        for delta in &journal {
            mirror.apply_delta(delta);
        }

        // Late/stale removal under the superseded generation must be rejected:
        // the gen-8 image survives, identical to source truth.
        let mut late = RenderDelta::default();
        late.images_removed.push(crate::RenderNodeId {
            index: 3,
            generation: 7,
        });
        mirror.apply_delta(&late);
        assert!(mirror.images.get(n3b).is_some());
        assert_eq!(mirror.images.get(n3b), truth.images.get(n3b));

        // Direct stale probes are rejected too.
        assert!(!mirror.images.remove(n3));
        assert!(!mirror.images.set(n3, img_b));
    }

    // -- apply_delta removal-membership index -------------------------------

    const fn rid(index: u32, generation: u32) -> crate::RenderNodeId {
        crate::RenderNodeId { index, generation }
    }

    /// Independent oracle: the borrowed lookup must agree with the original
    /// `slice.contains` on every probe, for every list shape.
    fn assert_membership_matches_linear(
        list: &[crate::RenderNodeId],
        probes: &[crate::RenderNodeId],
    ) {
        let lookup = RemovalLookup::new(list);
        for &probe in probes {
            assert_eq!(
                lookup.contains(probe),
                list.contains(&probe),
                "lookup disagreed with linear scan for probe {probe:?} in {list:?}"
            );
        }
    }

    #[test]
    fn removal_lookup_matches_linear_scan_across_shapes() {
        // Present/absent ids, one slot at several generations (incl. 0 and
        // u32::MAX), and indices absent from every fixture.
        let probes = [
            rid(0, 0),
            rid(0, 1),
            rid(1, 0),
            rid(2, 0),
            rid(2, 3),
            rid(3, 0),
            rid(3, 5),
            rid(4, 4),
            rid(5, 0),
            rid(5, 7),
            rid(5, u32::MAX),
            rid(7, 0),
            rid(63, 0),
            rid(64, 0),
            rid(u32::MAX, u32::MAX),
        ];

        // Empty, single, and tiny unordered (linear fallback).
        assert_membership_matches_linear(&[], &probes);
        assert_membership_matches_linear(&[rid(1, 0)], &probes);
        assert_membership_matches_linear(&[rid(3, 0), rid(1, 0), rid(2, 0)], &probes);

        // Small ordered lists stay on the linear path but must still agree.
        let small_asc = [rid(0, 0), rid(1, 0), rid(3, 0), rid(4, 0)];
        let small_desc = [rid(4, 0), rid(3, 0), rid(1, 0), rid(0, 0)];
        assert_membership_matches_linear(&small_asc, &probes);
        assert_membership_matches_linear(&small_desc, &probes);

        // Large ascending and descending (binary paths), with a duplicate.
        let mut asc: Vec<crate::RenderNodeId> = (0..64u32).map(|i| rid(i, 0)).collect();
        asc.push(rid(63, 0));
        let mut desc = asc.clone();
        desc.reverse();
        assert_membership_matches_linear(&asc, &probes);
        assert_membership_matches_linear(&desc, &probes);

        // Large ascending over one slot's sampled generations, including MAX.
        let mut same_slot: Vec<crate::RenderNodeId> = (0..20u32).map(|g| rid(5, g)).collect();
        same_slot.push(rid(5, u32::MAX));
        assert_membership_matches_linear(&same_slot, &probes);

        // Large unsorted: the explicitly retained linear worst case.
        let mut unsorted: Vec<crate::RenderNodeId> = (0..64u32).map(|i| rid(i, 0)).collect();
        unsorted.swap(0, 63);
        assert_membership_matches_linear(&unsorted, &probes);

        // All-duplicate list (equal keys are trivially ordered).
        let dups = [rid(2, 0), rid(2, 0), rid(2, 0), rid(2, 0)];
        assert_membership_matches_linear(&dups, &probes);
    }

    /// Structural (not timing) proof that large ordered removal lists take the
    /// binary path: an accidental all-linear implementation fails here.
    #[test]
    fn removal_lookup_selects_binary_path_for_large_ordered_lists() {
        let asc: Vec<crate::RenderNodeId> = (0..64u32).map(|i| rid(i, 0)).collect();
        assert!(matches!(
            RemovalLookup::new(&asc),
            RemovalLookup::Ascending(_)
        ));

        let desc: Vec<crate::RenderNodeId> = (0..64u32).rev().map(|i| rid(i, 0)).collect();
        assert!(matches!(
            RemovalLookup::new(&desc),
            RemovalLookup::Descending(_)
        ));

        // Large but unsorted: retained linear fallback (the old worst case).
        let mut unsorted = asc.clone();
        unsorted.swap(0, 63);
        assert!(matches!(
            RemovalLookup::new(&unsorted),
            RemovalLookup::Linear(_)
        ));

        // Ordered but below the bounded tiny-list heuristic.
        let tiny = [rid(0, 0), rid(1, 0), rid(2, 0)];
        assert!(matches!(RemovalLookup::new(&tiny), RemovalLookup::Linear(_)));

        // Empty: no classification runs and membership is constant false.
        assert!(matches!(RemovalLookup::new(&[]), RemovalLookup::Empty));
        assert!(!RemovalLookup::new(&[]).contains(rid(0, 0)));
    }

    /// Integration control for the ordered-removal fast path: a delta whose
    /// removal lists are large and ascending (binary path) must apply exactly
    /// the decisions the linear oracle would — same-delta create+remove pairs
    /// skip, surviving nodes stay live, a set whose id is also removed never
    /// materializes an instance row, and an unmatched set still applies.
    /// Membership equivalence plus unchanged guards is the proof; no timing.
    #[test]
    fn apply_delta_ordered_removal_lists_keep_linear_membership_outcome() {
        let mut world = RenderWorld::new();
        let ids: Vec<crate::RenderNodeId> = (0..48u32)
            .map(|i| world.nodes.create(spatial(i as f32)))
            .collect();

        // Odd-index nodes: removed AND re-created in the same delta.
        let node_victims: Vec<crate::RenderNodeId> = ids
            .iter()
            .copied()
            .enumerate()
            .filter(|(i, _)| i % 2 == 1)
            .map(|(_, id)| id)
            .collect();
        // Even-index nodes: live, but their panel is set AND removed here.
        let panel_victims: Vec<crate::RenderNodeId> = ids
            .iter()
            .copied()
            .enumerate()
            .filter(|(i, _)| i % 2 == 0)
            .map(|(_, id)| id)
            .collect();
        assert!(node_victims.len() >= RemovalLookup::LINEAR_THRESHOLD);
        assert!(panel_victims.len() >= RemovalLookup::LINEAR_THRESHOLD);

        let panel = PanelInstance {
            style: PanelStyle {
                radius: 0.0,
                top_color: [0.; 4],
                bottom_color: [0.; 4],
                state: crate::VisualState::Unfocused,
                border_top_sides: None,
                border_bottom: None,
            },
            paint_key: PaintKey { order: 0, layer: 0 },
        };
        let text = TextInstance {
            run: TextRunHandle {
                index: 0,
                generation: 0,
            },
            style: TextStyle {
                font_size: 10.0,
                color: [255; 4],
                alignment: crate::TextAlign::Center,
            },
            paint_key: PaintKey { order: 0, layer: 0 },
        };

        // A live (even) id whose text is set with no matching removal.
        let set_only = ids[0];
        let mut delta = RenderDelta::default();
        for &v in &node_victims {
            delta.nodes_removed.push(v);
            delta.nodes_created.push((v, spatial(100.0)));
        }
        for &v in &panel_victims {
            delta.panels_set.push((v, panel.clone()));
            delta.panels_removed.push(v);
        }
        delta.texts_set.push((set_only, text));

        world.apply_delta(&delta);

        // Node liveness matches the independent linear oracle exactly.
        for &id in &ids {
            assert_eq!(
                world.nodes.is_live(id),
                !node_victims.contains(&id),
                "node {id:?} liveness diverged from the linear oracle"
            );
        }
        for &v in &node_victims {
            assert_eq!(world.nodes.generation_at(v.index), 1);
        }
        for &v in &panel_victims {
            assert!(world.panels.get(v).is_none());
        }
        assert!(world.texts.get(set_only).is_some());

        // Preserved observable: a membership-skipped set never materializes an
        // instance row, so the panels table stays unallocated for those ids.
        let metrics = world.memory_metrics();
        assert_eq!(metrics.panel_rows, 0);
        assert_eq!(metrics.text_rows, set_only.index as usize + 1);
    }

    /// An upload for a handle this world has never seen materializes identity
    /// at the exact index/generation; a region on the now-live handle leaves
    /// metadata untouched (payloads belong to backend mirrors).
    #[test]
    fn upload_adopts_exact_identity_and_region_is_metadata_noop() {
        let mut mirror = RenderWorld::new();
        // Source-side handle this fresh mirror does not know yet.
        let handle = crate::TextureHandle {
            index: 2,
            generation: 3,
        };
        let meta = TextureMeta {
            format: crate::TextureFormat::Rgba8Unorm,
            width: 8,
            height: 4,
            opaque: false,
        };
        let mut d = RenderDelta::default();
        d.textures.push(TextureEvent::Upload {
            texture: handle,
            format: meta.format,
            width: meta.width,
            height: meta.height,
            opaque: meta.opaque,
            data: std::sync::Arc::new(Vec::new()),
        });
        mirror.apply_delta(&d);
        assert_eq!(mirror.texture_meta(handle), Some(&meta));

        // Region on the now-live handle: identity unchanged, metadata untouched.
        let mut d = RenderDelta::default();
        d.textures.push(TextureEvent::UploadRegion {
            texture: handle,
            format: meta.format,
            region: TextureRegion {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            data: vec![0; 4],
        });
        mirror.apply_delta(&d);
        assert_eq!(mirror.texture_meta(handle), Some(&meta));
        // Identity survived: same-generation free still succeeds.
        assert!(mirror.destroy_texture(handle));
    }

    /// Region-before-create: a region event for a texture this world does not
    /// know must never materialize identity. Debug builds trap it as a
    /// producer-causality bug; release builds skip the event entirely.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "upload region")]
    fn upload_region_before_create_traps_in_debug() {
        let mut mirror = RenderWorld::new();
        let handle = crate::TextureHandle {
            index: 5,
            generation: 2,
        };
        let mut d = RenderDelta::default();
        d.textures.push(TextureEvent::UploadRegion {
            texture: handle,
            format: crate::TextureFormat::Rgba8Unorm,
            region: TextureRegion {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            data: vec![0; 4],
        });
        mirror.apply_delta(&d);
    }

    /// Release-build half of region-before-create: unknown/stale region events
    /// are skipped, leaving no identity behind for the phantom handle.
    #[test]
    #[cfg(not(debug_assertions))]
    fn upload_region_before_create_is_skipped_in_release() {
        let mut mirror = RenderWorld::new();
        let handle = crate::TextureHandle {
            index: 5,
            generation: 2,
        };
        let mut d = RenderDelta::default();
        d.textures.push(TextureEvent::UploadRegion {
            texture: handle,
            format: crate::TextureFormat::Rgba8Unorm,
            region: TextureRegion {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            data: vec![0; 4],
        });
        mirror.apply_delta(&d);
        assert!(
            mirror.texture_meta(handle).is_none(),
            "region on unknown/stale handle must not materialize identity"
        );
    }

    /// Known-handle metadata mismatch: when an upload's metadata differs from
    /// this world's stale local knowledge (here the mirror missed the source's
    /// destroy+recreate and still holds the dead generation's meta), the
    /// mirror must follow the source — the incoming upload is the identity
    /// authority for its own generation.
    #[test]
    fn upload_known_meta_mismatch_follows_source() {
        let mut mirror = RenderWorld::new();
        let old_meta = TextureMeta {
            format: crate::TextureFormat::Bgra8UnormSrgb,
            width: 4,
            height: 4,
            opaque: true,
        };
        let old = crate::TextureHandle {
            index: 3,
            generation: 0,
        };
        let mut d = RenderDelta::default();
        d.textures.push(TextureEvent::Upload {
            texture: old,
            format: old_meta.format,
            width: old_meta.width,
            height: old_meta.height,
            opaque: old_meta.opaque,
            data: Arc::new(Vec::new()),
        });
        mirror.apply_delta(&d);
        assert_eq!(mirror.texture_meta(old), Some(&old_meta));

        // Source destroyed + recreated the slot at the next generation with
        // different metadata; the mirror sees only the new upload.
        let new_meta = TextureMeta {
            format: crate::TextureFormat::Rgba8Unorm,
            width: 9,
            height: 7,
            opaque: false,
        };
        let new = crate::TextureHandle {
            index: 3,
            generation: 1,
        };
        let mut d = RenderDelta::default();
        d.textures.push(TextureEvent::Upload {
            texture: new,
            format: new_meta.format,
            width: new_meta.width,
            height: new_meta.height,
            opaque: new_meta.opaque,
            data: Arc::new(Vec::new()),
        });
        mirror.apply_delta(&d);
        assert_eq!(mirror.texture_meta(new), Some(&new_meta));
        assert_eq!(mirror.texture_meta(old), None, "old generation stays dead");
        // Identity followed the source exactly: same-generation free works.
        assert!(mirror.destroy_texture(new));
        assert!(!mirror.destroy_texture(old));
    }

    /// TextRunEvent::Set on a fresh mirror adopts the exact handle: content is
    /// readable through the source-side id without any prior creation event.
    #[test]
    fn text_run_set_on_fresh_mirror_adopts_exact_handle() {
        let mut mirror = RenderWorld::new();
        let run = TextRunHandle {
            index: 0,
            generation: 0,
        };
        let mut d = RenderDelta::default();
        d.text_runs.push(TextRunEvent::Set {
            run,
            content: Arc::from("hello"),
        });
        mirror.apply_delta(&d);
        assert_eq!(mirror.text_run_content(run).as_deref(), Some("hello"));
    }

    /// Extended delta≡rebuild oracle: replaying typed deltas into a fresh
    /// mirror reproduces the source across ALL registries — nodes (slot +
    /// generation + fields), every instance table, the texture registry
    /// (per-handle metadata + generation), and the text-run registry
    /// (content + generation).
    #[test]
    fn delta_replay_mirror_matches_source_across_registries() {
        let mut truth = RenderWorld::new();
        let mut journal: Vec<RenderDelta> = Vec::new();
        let mut d = RenderDelta::default();

        let na = truth.nodes.create(spatial(1.0));
        d.nodes_created
            .push((na, truth.nodes.get(na).unwrap().clone()));
        let nb = truth.nodes.create(spatial(20.0));
        d.nodes_created
            .push((nb, truth.nodes.get(nb).unwrap().clone()));
        let nc = truth.nodes.create(spatial(40.0));
        d.nodes_created
            .push((nc, truth.nodes.get(nc).unwrap().clone()));

        // Resources: two textures + one text run, uploaded through deltas.
        let meta_a = TextureMeta {
            format: crate::TextureFormat::Bgra8UnormSrgb,
            width: 4,
            height: 4,
            opaque: true,
        };
        let tex_a = truth.create_texture(meta_a);
        let meta_b = TextureMeta {
            format: crate::TextureFormat::R8Unorm,
            width: 2,
            height: 6,
            opaque: false,
        };
        let tex_b = truth.create_texture(meta_b);
        d.textures.push(TextureEvent::Upload {
            texture: tex_a,
            format: meta_a.format,
            width: meta_a.width,
            height: meta_a.height,
            opaque: meta_a.opaque,
            data: Arc::new(Vec::new()),
        });
        d.textures.push(TextureEvent::Upload {
            texture: tex_b,
            format: meta_b.format,
            width: meta_b.width,
            height: meta_b.height,
            opaque: meta_b.opaque,
            data: Arc::new(Vec::new()),
        });
        let run_a = truth.create_text_run(Arc::from("alpha"));
        d.text_runs.push(TextRunEvent::Set {
            run: run_a,
            content: Arc::from("alpha"),
        });

        // Instances bound to nodes/resources.
        truth
            .panels
            .ensure_generation(na.index, truth.nodes.generation_at(na.index));
        let panel = PanelInstance {
            style: PanelStyle {
                radius: 2.0,
                top_color: [0.1; 4],
                bottom_color: [0.2; 4],
                state: crate::VisualState::Hovered,
                border_top_sides: None,
                border_bottom: None,
            },
            paint_key: PaintKey {
                order: 10,
                layer: 0,
            },
        };
        truth.panels.set(na, panel.clone());
        d.panels_set.push((na, panel));

        truth
            .images
            .ensure_generation(nb.index, truth.nodes.generation_at(nb.index));
        let image = ImageInstance {
            texture: tex_a,
            resampling: crate::ImageResampling::default(),
            paint_key: PaintKey {
                order: 11,
                layer: 1,
            },
        };
        truth.images.set(nb, image.clone());
        d.images_set.push((nb, image));

        truth
            .texts
            .ensure_generation(nc.index, truth.nodes.generation_at(nc.index));
        let text = TextInstance {
            run: run_a,
            style: TextStyle {
                font_size: 10.0,
                color: [255; 4],
                alignment: crate::TextAlign::Center,
            },
            paint_key: PaintKey {
                order: 12,
                layer: 2,
            },
        };
        truth.texts.set(nc, text.clone());
        d.texts_set.push((nc, text));
        journal.push(d);

        // Churn: content swap, node update, text-run recycle, texture recycle,
        // node removal (its panel row ghosts identically on both sides).
        let mut d2 = RenderDelta::default();
        assert!(truth.set_text_run(run_a, Arc::from("gamma")));
        d2.text_runs.push(TextRunEvent::Set {
            run: run_a,
            content: Arc::from("gamma"),
        });

        assert!(truth.nodes.update(nb, spatial(25.0)));
        d2.nodes_updated
            .push((nb, truth.nodes.get(nb).unwrap().clone()));

        let run_b = truth.create_text_run(Arc::from("beta"));
        d2.text_runs.push(TextRunEvent::Set {
            run: run_b,
            content: Arc::from("beta"),
        });
        assert!(truth.destroy_text_run(run_b));
        d2.text_runs.push(TextRunEvent::Free(run_b));
        let run_c = truth.create_text_run(Arc::from("delta")); // recycles slot, gen bump
        d2.text_runs.push(TextRunEvent::Set {
            run: run_c,
            content: Arc::from("delta"),
        });

        assert!(truth.destroy_texture(tex_a));
        d2.textures.push(TextureEvent::Remove(tex_a));
        let tex_c = truth.create_texture(meta_a); // recycles tex_a's slot at gen 1
        d2.textures.push(TextureEvent::Upload {
            texture: tex_c,
            format: meta_a.format,
            width: meta_a.width,
            height: meta_a.height,
            opaque: meta_a.opaque,
            data: Arc::new(Vec::new()),
        });

        assert!(truth.nodes.remove(na));
        d2.nodes_removed.push(na);
        journal.push(d2);

        let mut mirror = RenderWorld::new();
        for delta in &journal {
            mirror.apply_delta(delta);
        }

        // Nodes: full slot/generation/field parity.
        assert_eq!(mirror.nodes.entries_len(), truth.nodes.entries_len());
        for i in 0..truth.nodes.entries_len() {
            let id = crate::RenderNodeId {
                index: i as u32,
                generation: truth.nodes.generation_at(i as u32),
            };
            assert_eq!(
                mirror.nodes.generation_at(i as u32),
                truth.nodes.generation_at(i as u32),
                "node generation drifted at slot {i}"
            );
            assert_eq!(
                mirror.nodes.get(id).map(|r| (r.x, r.spawn_order)),
                truth.nodes.get(id).map(|r| (r.x, r.spawn_order)),
                "node record diverged at slot {i}"
            );
        }

        // Instances: gen-aware iterator parity per table.
        assert_eq!(
            mirror.panels.iter().collect::<Vec<_>>(),
            truth.panels.iter().collect::<Vec<_>>()
        );
        assert_eq!(
            mirror.images.iter().collect::<Vec<_>>(),
            truth.images.iter().collect::<Vec<_>>()
        );
        assert_eq!(
            mirror.texts.iter().collect::<Vec<_>>(),
            truth.texts.iter().collect::<Vec<_>>()
        );

        // Texture registry: per-slot generation + metadata parity (including
        // the reserved fallback slot 0).
        assert_eq!(
            mirror.textures.meta.len(),
            truth.textures.meta.len(),
            "texture table size diverged"
        );
        for i in 0..truth.textures.meta.len() {
            assert_eq!(
                mirror.textures.generations[i], truth.textures.generations[i],
                "texture generation diverged at slot {i}"
            );
            let handle = crate::TextureHandle {
                index: i as u32,
                generation: truth.textures.generations[i],
            };
            assert_eq!(
                mirror.texture_meta(handle),
                truth.texture_meta(handle),
                "texture metadata diverged at slot {i}"
            );
        }

        // Text-run registry: content + generation parity.
        assert_eq!(
            mirror.text_runs.content.len(),
            truth.text_runs.content.len(),
            "text-run table size diverged"
        );
        for i in 0..truth.text_runs.content.len() {
            assert_eq!(
                mirror.text_runs.generations[i], truth.text_runs.generations[i],
                "text-run generation diverged at slot {i}"
            );
            let handle = TextRunHandle {
                index: i as u32,
                generation: truth.text_runs.generations[i],
            };
            assert_eq!(
                mirror.text_run_content(handle),
                truth.text_run_content(handle),
                "text-run content diverged at slot {i}"
            );
        }

        // Spot-check the recycled identities specifically.
        assert_eq!(truth.texture_meta(tex_c), Some(&meta_a));
        assert_eq!(mirror.texture_meta(tex_c), truth.texture_meta(tex_c));
        assert_eq!(truth.text_run_content(run_c).as_deref(), Some("delta"));
        assert_eq!(
            mirror.text_run_content(run_c),
            truth.text_run_content(run_c)
        );
    }

    // -- storage metrics (readonly diagnostics) ----------------------------

    /// A fresh world: every `Vec::new()` table is guaranteed allocation-free
    /// (`capacity() == 0` is a documented `Vec::new` guarantee — no
    /// allocator assumptions), and the texture registry already holds its
    /// reserved fallback slot 0.
    #[test]
    fn storage_metrics_empty_world_is_zero_except_reserved_fallback() {
        let world = RenderWorld::new();
        let m = world.memory_metrics();

        assert_eq!(m.node_slots, 0);
        assert_eq!(m.node_live, 0);
        assert_eq!(m.node_free_slots, 0);
        assert_eq!(m.node_entries_capacity_bytes, 0);
        assert_eq!(m.node_generations_capacity_bytes, 0);
        assert_eq!(m.node_free_capacity_bytes, 0);
        assert_eq!(m.panel_rows, 0);
        assert_eq!(m.panel_rows_populated, 0);
        assert_eq!(m.panel_rows_capacity_bytes, 0);
        assert_eq!(m.image_rows, 0);
        assert_eq!(m.image_rows_populated, 0);
        assert_eq!(m.image_rows_capacity_bytes, 0);
        assert_eq!(m.text_rows, 0);
        assert_eq!(m.text_rows_populated, 0);
        assert_eq!(m.text_rows_capacity_bytes, 0);
        assert_eq!(m.text_run_slots, 0);
        assert_eq!(m.text_run_slots_occupied, 0);
        assert_eq!(m.text_run_shared_references, 0);
        assert_eq!(m.text_run_free_slots, 0);
        assert_eq!(m.text_shared_ref_bytes, 0);
        assert_eq!(m.text_run_content_capacity_bytes, 0);
        assert_eq!(m.text_run_generations_capacity_bytes, 0);
        assert_eq!(m.text_run_free_capacity_bytes, 0);

        // Reserved fallback texture at slot 0: occupied from construction.
        assert_eq!(m.texture_slots, 1);
        assert_eq!(m.texture_slots_occupied, 1);
        assert_eq!(m.texture_free_slots, 0);
        // These are the only non-guaranteed capacities in a fresh world, so
        // their byte figures are checked against the actual Vec oracle.
        assert_eq!(
            m.texture_meta_capacity_bytes,
            world.textures.meta.capacity() * std::mem::size_of::<Option<TextureMeta>>()
        );
        assert_eq!(
            m.texture_generations_capacity_bytes,
            world.textures.generations.capacity() * std::mem::size_of::<u32>()
        );
        assert_eq!(
            m.texture_free_capacity_bytes,
            world.textures.free.capacity() * std::mem::size_of::<u32>()
        );
    }

    /// Counts track creation and removal; freed slots/rows are RETAINED
    /// (lengths stay, occupancy drops, in-place-mutated vecs keep their
    /// exact capacity). Capacity bytes are validated against the actual
    /// private Vecs and their actual element types — the oracle — instead
    /// of any allocator assumption.
    #[test]
    fn storage_metrics_follows_create_remove_and_retains_slots() {
        let mut world = RenderWorld::new();

        // Two nodes; one panel, image, and text row; one texture; one text
        // run. Tiny on purpose so every count stays literal-checkable.
        let n0 = world.nodes.create(spatial(1.0));
        let n1 = world.nodes.create(spatial(2.0));
        world
            .panels
            .ensure_generation(n0.index, world.nodes.generation_at(n0.index));
        let panel = PanelInstance {
            style: PanelStyle {
                radius: 1.0,
                top_color: [0.; 4],
                bottom_color: [0.; 4],
                state: crate::VisualState::Unfocused,
                border_top_sides: None,
                border_bottom: None,
            },
            paint_key: PaintKey { order: 0, layer: 0 },
        };
        assert!(world.panels.set(n0, panel));
        world
            .images
            .ensure_generation(n1.index, world.nodes.generation_at(n1.index));
        let image = ImageInstance {
            texture: crate::TextureHandle {
                index: 0,
                generation: 0,
            },
            resampling: crate::ImageResampling::default(),
            paint_key: PaintKey { order: 1, layer: 0 },
        };
        assert!(world.images.set(n1, image));
        world
            .texts
            .ensure_generation(n1.index, world.nodes.generation_at(n1.index));
        let run = world.create_text_run(Arc::from("hello"));
        let text = TextInstance {
            run,
            style: TextStyle {
                font_size: 12.0,
                color: [255; 4],
                alignment: crate::TextAlign::Left,
            },
            paint_key: PaintKey { order: 2, layer: 0 },
        };
        assert!(world.texts.set(n1, text));
        let meta = TextureMeta {
            format: crate::TextureFormat::Bgra8UnormSrgb,
            width: 2,
            height: 2,
            opaque: true,
        };
        let tex = world.create_texture(meta);

        let full = world.memory_metrics();
        assert_eq!(full.node_slots, 2);
        assert_eq!(full.node_live, 2);
        assert_eq!(full.node_free_slots, 0);
        assert_eq!(full.panel_rows, 1);
        assert_eq!(full.panel_rows_populated, 1);
        assert_eq!(full.image_rows, 2);
        assert_eq!(full.image_rows_populated, 1);
        assert_eq!(full.text_rows, 2);
        assert_eq!(full.text_rows_populated, 1);
        // Reserved fallback slot 0 plus the one created texture.
        assert_eq!(full.texture_slots, 2);
        assert_eq!(full.texture_slots_occupied, 2);
        assert_eq!(full.texture_free_slots, 0);
        assert_eq!(full.text_run_slots, 1);
        assert_eq!(full.text_run_slots_occupied, 1);
        assert_eq!(full.text_run_shared_references, 0);
        assert_eq!(full.text_run_free_slots, 0);
        assert_eq!(full.text_shared_ref_bytes, 5); // "hello".len()

        assert_eq!(
            full.node_entries_capacity_bytes,
            world.nodes.entries.capacity() * std::mem::size_of::<Option<SpatialRecord>>()
        );
        assert_eq!(
            full.node_generations_capacity_bytes,
            world.nodes.generations.capacity() * std::mem::size_of::<u32>()
        );
        assert_eq!(
            full.node_free_capacity_bytes,
            world.nodes.free.capacity() * std::mem::size_of::<u32>()
        );
        assert_eq!(
            full.panel_rows_capacity_bytes,
            world.panels.slots.capacity() * std::mem::size_of::<Option<PanelInstance>>()
                + world.panels.generations.capacity() * std::mem::size_of::<u32>()
                + world.panels.terminal_sealed.capacity() * std::mem::size_of::<u64>()
        );
        assert_eq!(
            full.image_rows_capacity_bytes,
            world.images.slots.capacity() * std::mem::size_of::<Option<ImageInstance>>()
                + world.images.generations.capacity() * std::mem::size_of::<u32>()
                + world.images.terminal_sealed.capacity() * std::mem::size_of::<u64>()
        );
        assert_eq!(
            full.text_rows_capacity_bytes,
            world.texts.slots.capacity() * std::mem::size_of::<Option<TextInstance>>()
                + world.texts.generations.capacity() * std::mem::size_of::<u32>()
                + world.texts.terminal_sealed.capacity() * std::mem::size_of::<u64>()
        );
        assert_eq!(
            full.texture_meta_capacity_bytes,
            world.textures.meta.capacity() * std::mem::size_of::<Option<TextureMeta>>()
        );
        assert_eq!(
            full.texture_generations_capacity_bytes,
            world.textures.generations.capacity() * std::mem::size_of::<u32>()
        );
        assert_eq!(
            full.texture_free_capacity_bytes,
            world.textures.free.capacity() * std::mem::size_of::<u32>()
        );
        assert_eq!(
            full.text_run_content_capacity_bytes,
            world.text_runs.content.capacity() * std::mem::size_of::<Option<Arc<str>>>()
        );
        assert_eq!(
            full.text_run_generations_capacity_bytes,
            world.text_runs.generations.capacity() * std::mem::size_of::<u32>()
        );
        assert_eq!(
            full.text_run_free_capacity_bytes,
            world.text_runs.free.capacity() * std::mem::size_of::<u32>()
        );

        // Removals free rows/slots but RETAIN them.
        assert!(world.panels.remove(n0));
        assert!(world.nodes.remove(n0));
        assert!(world.destroy_texture(tex));
        assert!(world.destroy_text_run(run));

        let freed = world.memory_metrics();
        assert_eq!(freed.node_slots, 2); // slot retained, now free-listed
        assert_eq!(freed.node_live, 1);
        assert_eq!(freed.node_free_slots, 1);
        assert_eq!(freed.panel_rows, 1); // row retained, now empty
        assert_eq!(freed.panel_rows_populated, 0);
        assert_eq!(freed.texture_slots, 2);
        assert_eq!(freed.texture_slots_occupied, 1); // fallback only
        assert_eq!(freed.texture_free_slots, 1);
        assert_eq!(freed.text_run_slots, 1);
        assert_eq!(freed.text_run_slots_occupied, 0);
        assert_eq!(freed.text_run_free_slots, 1);
        assert_eq!(freed.text_shared_ref_bytes, 0);

        // Untouched rows keep their occupancy; the text row stays populated
        // even though its run handle is now dead — `*_rows_populated` is
        // storage occupancy, never semantic resource validity.
        assert_eq!(freed.image_rows_populated, 1);
        assert_eq!(freed.text_rows_populated, 1);
        // Vecs mutated only in place on these removal paths (no push/pop)
        // keep their exact capacity; free-list vecs grew via push, so they
        // are compared against the live Vec oracle instead.
        assert_eq!(freed.node_entries_capacity_bytes, full.node_entries_capacity_bytes);
        assert_eq!(freed.node_generations_capacity_bytes, full.node_generations_capacity_bytes);
        assert_eq!(freed.panel_rows_capacity_bytes, full.panel_rows_capacity_bytes);
        assert_eq!(freed.texture_meta_capacity_bytes, full.texture_meta_capacity_bytes);
        assert_eq!(
            freed.texture_generations_capacity_bytes,
            full.texture_generations_capacity_bytes
        );
        assert_eq!(
            freed.text_run_content_capacity_bytes,
            full.text_run_content_capacity_bytes
        );
        assert_eq!(
            freed.text_run_generations_capacity_bytes,
            full.text_run_generations_capacity_bytes
        );
        assert_eq!(
            freed.node_free_capacity_bytes,
            world.nodes.free.capacity() * std::mem::size_of::<u32>()
        );
        assert_eq!(
            freed.texture_free_capacity_bytes,
            world.textures.free.capacity() * std::mem::size_of::<u32>()
        );
        assert_eq!(
            freed.text_run_free_capacity_bytes,
            world.text_runs.free.capacity() * std::mem::size_of::<u32>()
        );
    }

    /// Shared-`Arc` text content is accounted PER REFERENCE: two run slots
    /// pointing at one allocation contribute its bytes twice. The `clone`
    /// below is an intentional alias — both slots must reference the SAME
    /// allocation, otherwise this test could not distinguish per-reference
    /// accounting from per-unique-allocation accounting.
    #[test]
    fn storage_metrics_shared_text_refs_count_per_reference() {
        let mut world = RenderWorld::new();
        let shared: Arc<str> = Arc::from("hello"); // 5 bytes
        let run_a = world.create_text_run(shared.clone());
        let run_b = world.create_text_run(shared);
        // Separate actual resources: distinct handles (indices), not one
        // slot counted twice.
        assert_ne!(run_a, run_b);

        let m = world.memory_metrics();
        assert_eq!(m.text_run_slots, 2);
        assert_eq!(m.text_run_slots_occupied, 2); // two shared-ref slots
        assert_eq!(m.text_run_shared_references, 2);
        assert_eq!(m.text_shared_ref_bytes, 10); // 5 bytes x 2 references
        assert_eq!(
            m.text_run_content_capacity_bytes,
            world.text_runs.content.capacity() * std::mem::size_of::<Option<Arc<str>>>()
        );

        // Freeing one reference halves the sum; the surviving slot keeps its
        // own reference bytes.
        assert!(world.destroy_text_run(run_a));
        let m = world.memory_metrics();
        assert_eq!(m.text_run_slots, 2); // slot retained
        assert_eq!(m.text_run_slots_occupied, 1);
        assert_eq!(m.text_run_shared_references, 0);
        assert_eq!(m.text_run_free_slots, 1);
        assert_eq!(m.text_shared_ref_bytes, 5);
        assert_eq!(world.text_run_content(run_b).as_deref(), Some("hello"));

        // The recycled slot returns at a bumped generation, so coexisting
        // rows carry separate generations too.
        let run_c = world.create_text_run(Arc::from("hi"));
        assert_eq!(run_c.index, run_a.index);
        assert_eq!(run_c.generation, run_a.generation + 1);
        let m = world.memory_metrics();
        assert_eq!(m.text_run_slots, 2);
        assert_eq!(m.text_run_slots_occupied, 2);
        assert_eq!(m.text_run_shared_references, 0);
        assert_eq!(m.text_shared_ref_bytes, 5 + 2); // "hello" + "hi"
    }

    /// The metrics reader is a pure read: repeated snapshots are identical,
    /// nothing observable changes (identities resolve, same-generation
    /// mutations still succeed, text `Arc` refcounts are untouched), and
    /// later mutations are still reflected.
    #[test]
    fn storage_metrics_does_not_mutate_state_or_refcounts() {
        let mut world = RenderWorld::new();
        let n = world.nodes.create(spatial(3.0));
        world
            .panels
            .ensure_generation(n.index, world.nodes.generation_at(n.index));
        let panel = PanelInstance {
            style: PanelStyle {
                radius: 0.0,
                top_color: [0.; 4],
                bottom_color: [0.; 4],
                state: crate::VisualState::Unfocused,
                border_top_sides: None,
                border_bottom: None,
            },
            paint_key: PaintKey { order: 0, layer: 0 },
        };
        assert!(world.panels.set(n, panel));
        // The test keeps its own reference so the shared count is observable
        // from outside the table; this Arc coexists with the table's slot
        // on purpose (dropping it would leave the table as the only holder
        // and make the refcount assertion blind).
        let content: Arc<str> = Arc::from("payload");
        let run = world.create_text_run(content.clone());
        let refcount_before = Arc::strong_count(&content);

        let first = world.memory_metrics();
        assert_eq!(first.node_live, 1);
        assert_eq!(first.panel_rows_populated, 1);
        assert_eq!(first.text_run_slots_occupied, 1);
        assert_eq!(first.text_run_shared_references, 1);
        assert_eq!(first.text_shared_ref_bytes, 7); // "payload".len()

        // Repeated reads return identical snapshots.
        for _ in 0..3 {
            assert_eq!(world.memory_metrics(), first);
        }
        // No clone/drop side effects on the shared text allocation.
        assert_eq!(Arc::strong_count(&content), refcount_before);

        // Every identity still resolves exactly as before, and
        // same-generation mutations still succeed: nothing was disturbed.
        assert!(world.nodes.get(n).is_some());
        assert!(world.panels.get(n).is_some());
        assert_eq!(world.text_run_content(run).as_deref(), Some("payload"));
        assert!(world.set_text_run(run, Arc::from("swapped")));
        assert!(world.nodes.update(n, spatial(4.0)));
        let extra = world.nodes.create(spatial(5.0));
        assert_ne!(extra, n);

        // Subsequent mutations are reflected in later snapshots.
        let after = world.memory_metrics();
        assert_eq!(after.node_live, 2);
        assert_eq!(after.node_slots, 2);
        assert_eq!(after.text_shared_ref_bytes, 7); // "swapped".len()
        assert_eq!(after.text_run_shared_references, 0);
    }

    // -- terminal-generation quarantine ------------------------------------

    /// A live node at the terminal generation: removal retires the payload but
    /// the counter must never wrap to 0 and the index must never be recycled,
    /// so the old handle can never be aliased by a later create.
    #[test]
    fn node_terminal_generation_remove_quarantines_slot() {
        let mut t = NodeTable::new();
        let a = t.create(spatial(1.0));
        t.generations[a.index as usize] = u32::MAX;
        let terminal = crate::RenderNodeId {
            index: a.index,
            generation: u32::MAX,
        };
        assert!(t.is_live(terminal));

        assert!(t.remove(terminal));
        assert!(t.get(terminal).is_none());
        assert!(!t.is_live(terminal));
        assert_eq!(t.len(), 0);
        // No wrap, no recycle: the slot stays a dead MAX quarantine.
        assert_eq!(t.generations[a.index as usize], u32::MAX);
        assert!(t.free.is_empty(), "terminal slot must not be recycled");
        // A repeated remove of the sealed id is rejected.
        assert!(!t.remove(terminal));

        // A fresh create must grow PAST the quarantined slot, never reuse it.
        let b = t.create(spatial(2.0));
        assert_ne!(b.index, a.index, "quarantined index must never be recycled");
        assert_eq!(b.index, 1);
        assert_eq!(b.generation, 0);
        assert_ne!(b.generation, u32::MAX);
        assert!(t.get(terminal).is_none());
        assert!(t.is_live(b));
    }

    /// Pre-terminal (`MAX - 1`) node generations recycle exactly as before: the
    /// counter advances to MAX and the index returns to the free list.
    #[test]
    fn node_pre_terminal_generation_remove_recycles_normally() {
        let mut t = NodeTable::new();
        let a = t.create(spatial(1.0));
        t.generations[a.index as usize] = u32::MAX - 1;
        let pre = crate::RenderNodeId {
            index: a.index,
            generation: u32::MAX - 1,
        };
        assert!(t.remove(pre));
        assert_eq!(t.generations[a.index as usize], u32::MAX);
        assert_eq!(t.free, vec![a.index]);
        let b = t.create(spatial(2.0));
        assert_eq!(b.index, a.index);
        assert_eq!(b.generation, u32::MAX);
        assert!(t.is_live(b));
    }

    /// Texture `MAX` generation: free retires the metadata but never wraps to 0
    /// nor recycles the index; reserved slot 0 and double-free stay rejected.
    #[test]
    fn texture_terminal_generation_free_quarantines_slot() {
        let mut world = RenderWorld::new();
        let meta = TextureMeta {
            format: crate::TextureFormat::Rgba8Unorm,
            width: 2,
            height: 2,
            opaque: false,
        };
        let handle = world.create_texture(meta);
        assert_eq!(handle.index, 1, "slot 0 is the reserved fallback");
        world.textures.generations[handle.index as usize] = u32::MAX;
        let terminal = crate::TextureHandle {
            index: handle.index,
            generation: u32::MAX,
        };
        assert_eq!(world.texture_meta(terminal), Some(&meta));

        assert!(world.destroy_texture(terminal));
        assert!(world.texture_meta(terminal).is_none());
        assert_eq!(world.textures.generations[handle.index as usize], u32::MAX);
        assert!(world.textures.free.is_empty(), "terminal slot not recycled");
        assert!(!world.destroy_texture(terminal), "double free is rejected");

        // The quarantined index is never handed out again.
        let next = world.create_texture(meta);
        assert_ne!(next.index, handle.index);
        assert_eq!(next.index, 2);
        // Reserved slot 0 still rejects free and keeps generation 0.
        let fallback = crate::TextureHandle {
            index: 0,
            generation: 0,
        };
        assert!(!world.destroy_texture(fallback));
        assert_eq!(world.textures.generations[0], 0);
    }

    /// Text-run `MAX` generation: free retires the content but never wraps to 0
    /// nor recycles the index.
    #[test]
    fn text_run_terminal_generation_free_quarantines_slot() {
        let mut world = RenderWorld::new();
        let run = world.create_text_run(Arc::from("x"));
        assert_eq!(run.index, 0);
        world.text_runs.generations[run.index as usize] = u32::MAX;
        let terminal = TextRunHandle {
            index: run.index,
            generation: u32::MAX,
        };
        assert_eq!(world.text_run_content(terminal).as_deref(), Some("x"));

        assert!(world.destroy_text_run(terminal));
        assert!(world.text_run_content(terminal).is_none());
        assert_eq!(world.text_runs.generations[run.index as usize], u32::MAX);
        assert!(world.text_runs.free.is_empty(), "terminal slot not recycled");
        assert!(!world.destroy_text_run(terminal), "double free is rejected");

        let next = world.create_text_run(Arc::from("y"));
        assert_ne!(next.index, run.index);
        assert_eq!(next.index, 1);
    }

    // -- split instance-row representation (PR7 candidate controls) --------

    /// The split removes the interleaved row's alignment padding, so its
    /// element width is `payload + 4 B` with no per-row rounding. The
    /// reconstructed baseline row below is the oracle for that claim (it is
    /// built and read, not a magic row size). Row-storage bytes are the sum of
    /// the table's three actual `Vec` capacities, and the seal bitmap is
    /// absent until a `u32::MAX` removal.
    #[test]
    fn instance_rows_split_storage_beats_interleaved_baseline_row() {
        // The interleaved row this candidate replaced: split into parallel
        // Vecs, its `u32` generation no longer forces 8-byte row rounding.
        struct InterleavedRow<T> {
            generation: u32,
            instance: Option<T>,
        }
        let baseline = InterleavedRow::<ImageInstance> {
            generation: 0,
            instance: None,
        };
        let baseline_bytes = std::mem::size_of_val(&baseline);
        assert!(baseline.generation == 0 && baseline.instance.is_none());
        let split_bytes =
            std::mem::size_of::<Option<ImageInstance>>() + std::mem::size_of::<u32>();
        assert!(
            split_bytes < baseline_bytes,
            "split image row {split_bytes} B must undercut interleaved baseline {baseline_bytes} B"
        );

        let mut world = RenderWorld::new();
        let n = world.nodes.create(spatial(1.0));
        world
            .images
            .ensure_generation(n.index, world.nodes.generation_at(n.index));
        assert!(world.images.set(
            n,
            ImageInstance {
                texture: crate::TextureHandle {
                    index: 0,
                    generation: 0,
                },
                resampling: crate::ImageResampling::default(),
                paint_key: PaintKey { order: 0, layer: 0 },
            }
        ));

        // No `u32::MAX` removal happened: the seal bitmap is unallocated and
        // contributes zero bytes.
        assert_eq!(world.images.terminal_sealed.capacity(), 0);

        let m = world.memory_metrics();
        assert_eq!(
            m.image_rows_capacity_bytes,
            world.images.slots.capacity() * std::mem::size_of::<Option<ImageInstance>>()
                + world.images.generations.capacity() * std::mem::size_of::<u32>()
                + world.images.terminal_sealed.capacity() * std::mem::size_of::<u64>()
        );
        // The payload and generation arrays are index-parallel by
        // construction, so the row count also states the generation length.
        assert_eq!(m.image_rows, world.images.slots.len());
        assert_eq!(m.image_rows, world.images.generations.len());
        assert_eq!(m.image_rows_populated, 1);
    }

    /// Terminal sealing at `u32::MAX`: the generation never wraps, a duplicate
    /// MAX removal and a direct MAX set are rejected while sealed, and the
    /// node-guarded [`super::ImageTable::ensure_generation`] re-arms the
    /// legitimate same-generation MAX re-add. Ordinary removals never allocate
    /// the seal bitmap.
    #[test]
    fn instance_rows_terminal_seal_at_u32_max_never_wraps() {
        let mut world = RenderWorld::new();
        let n = world.nodes.create(spatial(1.0));
        let img = |order: u64| ImageInstance {
            texture: crate::TextureHandle {
                index: 0,
                generation: 0,
            },
            resampling: crate::ImageResampling::default(),
            paint_key: PaintKey { order, layer: 0 },
        };

        // Drive the row's stored generation to u32::MAX through the
        // node-guarded rebind (a 2^32-removal loop is not testable).
        world.images.ensure_generation(n.index, u32::MAX);
        let id = crate::RenderNodeId {
            index: n.index,
            generation: u32::MAX,
        };

        assert!(world.images.terminal_sealed.is_empty());
        // While unsealed, a same-generation MAX write is ordinary (no wrap).
        assert!(world.images.set(id, img(1)));
        assert_eq!(world.images.get(id), Some(&img(1)));

        // Terminal removal at MAX: takes the payload, seals, never wraps.
        assert!(world.images.remove(id));
        assert_eq!(world.images.get(id), None);
        assert_eq!(world.images.generations[n.index as usize], u32::MAX);
        assert!(!world.images.terminal_sealed.is_empty());

        // Sealed: a duplicate MAX removal and a direct MAX set are rejected.
        assert!(!world.images.remove(id));
        assert!(!world.images.set(id, img(2)));
        assert_eq!(world.images.get(id), None);

        // The seal bitmap's actual capacity is now part of the row figure.
        let m = world.memory_metrics();
        assert_eq!(
            m.image_rows_capacity_bytes,
            world.images.slots.capacity() * std::mem::size_of::<Option<ImageInstance>>()
                + world.images.generations.capacity() * std::mem::size_of::<u32>()
                + world.images.terminal_sealed.capacity() * std::mem::size_of::<u64>()
        );

        // The node-guarded rebind lifts the seal and re-admits the same
        // generation (the legitimate MAX-class re-add).
        world.images.ensure_generation(n.index, u32::MAX);
        assert!(world.images.set(id, img(3)));
        assert_eq!(world.images.get(id), Some(&img(3)));

        // An ordinary (non-MAX) removal never touches the seal bitmap.
        let n2 = world.nodes.create(spatial(2.0));
        world
            .images
            .ensure_generation(n2.index, world.nodes.generation_at(n2.index));
        assert!(world.images.set(n2, img(4)));
        assert!(world.images.remove(n2));
        assert_eq!(world.images.generations[n2.index as usize], 1);
        assert_eq!(world.images.terminal_sealed.len(), 1);
    }

    /// Ordering and identity controls: `iter` walks ascending slots with each
    /// row's FULL id; unset rows are holes and are skipped; a same-id replay
    /// overwrites in place; a gen-checked removal rejects the stale handle;
    /// and a rebind keeps the payload while re-binding the generation.
    #[test]
    fn instance_rows_ascending_holes_same_id_replay_and_rebind() {
        let mut world = RenderWorld::new();
        let img = |order: u64| ImageInstance {
            texture: crate::TextureHandle {
                index: 0,
                generation: 0,
            },
            resampling: crate::ImageResampling::default(),
            paint_key: PaintKey { order, layer: 0 },
        };
        let id_at = |index: u32, generation: u32| crate::RenderNodeId { index, generation };
        let full_ids = |world: &RenderWorld| -> Vec<(u32, u32)> {
            world
                .images
                .iter()
                .map(|(id, _)| (id.index, id.generation))
                .collect()
        };

        // Rows at slots 0, 1 and 3 — slot 2 is a hole. The table is exercised
        // directly, so no node backing is needed for slots 1 and 3.
        for index in [0u32, 1, 3] {
            world.images.ensure_generation(index, 0);
            assert!(world.images.set(id_at(index, 0), img(index as u64)));
        }
        assert_eq!(full_ids(&world), vec![(0, 0), (1, 0), (3, 0)]);

        // Same-id replay: a second set under the same id overwrites in place.
        assert!(world.images.set(id_at(1, 0), img(9)));
        assert_eq!(world.images.get(id_at(1, 0)), Some(&img(9)));
        assert_eq!(world.images.iter().count(), 3);

        // Removal bumps the generation, frees the payload, and rejects the
        // stale handle.
        assert!(world.images.remove(id_at(1, 0)));
        assert_eq!(world.images.get(id_at(1, 0)), None);
        assert!(!world.images.set(id_at(1, 0), img(10)));
        assert_eq!(world.images.generations[1], 1);
        assert_eq!(full_ids(&world), vec![(0, 0), (3, 0)]);

        // Rebind re-admits the slot under the new generation.
        world.images.ensure_generation(1, 1);
        assert!(world.images.set(id_at(1, 1), img(11)));
        assert_eq!(full_ids(&world), vec![(0, 0), (1, 1), (3, 0)]);

        // A rebind that changes the generation KEEPS the payload (the
        // interleaved baseline never cleared it either): the row simply
        // re-appears under its new id.
        world.images.ensure_generation(3, 5);
        assert_eq!(world.images.get(id_at(3, 0)), None);
        assert_eq!(world.images.get(id_at(3, 5)), Some(&img(3)));
        assert_eq!(full_ids(&world), vec![(0, 0), (1, 1), (3, 5)]);
    }

    #[test]
    fn draw_ref_size_and_alignment_guarantees() {
        assert_eq!(std::mem::size_of::<DrawRef>(), 12);
        assert_eq!(std::mem::align_of::<DrawRef>(), 4);
    }

    #[test]
    fn twenty_thousand_position_updates_produce_zero_order_changes() {
        let mut world = RenderWorld::new();
        let mut node_ids = Vec::with_capacity(20_000);
        for i in 0..20_000 {
            let id = world.create_node(spatial(i as f32));
            node_ids.push(id);
        }
        world.order_worklist.clear();

        // Perform 20,000 position updates
        for (i, &id) in node_ids.iter().enumerate() {
            let mut record = spatial((i + 1) as f32);
            record.x += 10.0;
            record.y += 20.0;
            assert!(world.update_node(id, record));
        }

        // Acceptance gate verification: 20K position updates produce ZERO ordering work
        assert!(world.order_worklist.is_empty());
        assert_eq!(world.order_worklist.len(), 0);
    }

    #[test]
    fn index_aware_mutations_classify_correctly() {
        let mut world = RenderWorld::new();
        let n0 = world.create_node(spatial(0.0));
        let n1 = world.create_node(spatial(1.0));
        world.order_worklist.clear();

        // Panel insert
        let p_inst = PanelInstance {
            style: PanelStyle {
                radius: 0.0,
                top_color: [1.0; 4],
                bottom_color: [1.0; 4],
                state: crate::VisualState::Unfocused,
                border_top_sides: None,
                border_bottom: None,
            },
            paint_key: PaintKey { order: 10, layer: 0 },
        };
        assert!(world.set_panel(n0, p_inst.clone()));
        assert_eq!(world.order_worklist.len(), 1);
        assert_eq!(
            world.order_worklist.changes[0],
            (
                DrawRef::new(n0, DrawKind::Panel),
                OrderChangeAction::Insert { key: PaintKey { order: 10, layer: 0 } }
            )
        );

        // Same paint key written again (styling/color change only) -> ZERO order worklist additions
        let mut p_inst_modified_style = p_inst.clone();
        p_inst_modified_style.style.top_color = [0.5; 4];
        assert!(world.set_panel(n0, p_inst_modified_style));
        assert_eq!(world.order_worklist.len(), 1, "identical paint key must not record order change");

        // Reposition with different paint key
        let mut p_inst_new_key = p_inst.clone();
        p_inst_new_key.paint_key = PaintKey { order: 25, layer: 0 };
        assert!(world.set_panel(n0, p_inst_new_key));
        assert_eq!(world.order_worklist.len(), 2);
        assert_eq!(
            world.order_worklist.changes[1],
            (
                DrawRef::new(n0, DrawKind::Panel),
                OrderChangeAction::Reposition {
                    old_key: PaintKey { order: 10, layer: 0 },
                    new_key: PaintKey { order: 25, layer: 0 },
                }
            )
        );

        // Image insert
        let img_inst = ImageInstance {
            texture: crate::TextureHandle { index: 0, generation: 0 },
            resampling: Default::default(),
            paint_key: PaintKey { order: 10, layer: 1 },
        };
        assert!(world.set_image(n1, img_inst.clone()));
        assert_eq!(world.order_worklist.len(), 3);
        assert_eq!(
            world.order_worklist.changes[2],
            (
                DrawRef::new(n1, DrawKind::Image),
                OrderChangeAction::Insert { key: PaintKey { order: 10, layer: 1 } }
            )
        );

        // Remove image
        assert!(world.remove_image(n1));
        assert_eq!(world.order_worklist.len(), 4);
        assert_eq!(
            world.order_worklist.changes[3],
            (DrawRef::new(n1, DrawKind::Image), OrderChangeAction::Remove)
        );

        // Remove node with attached panel -> removes panel and records removal
        assert!(world.remove_node(n0));
        assert_eq!(world.order_worklist.len(), 5);
        assert_eq!(
            world.order_worklist.changes[4],
            (DrawRef::new(n0, DrawKind::Panel), OrderChangeAction::Remove)
        );
    }

    #[test]
    fn rebase_creation_orders_marks_needs_bulk_rebuild() {
        let mut world = RenderWorld::new();
        let n0 = world.create_node(spatial(0.0));
        world.order_worklist.clear();

        assert!(world.rebase_creation_orders(&[(n0, 50)], 51));
        assert!(world.order_worklist.needs_bulk_rebuild);
    }

    fn test_panel_style() -> PanelStyle {
        PanelStyle {
            radius: 0.0,
            top_color: [1.0; 4],
            bottom_color: [1.0; 4],
            state: crate::VisualState::Unfocused,
            border_top_sides: None,
            border_bottom: None,
        }
    }

    #[test]
    fn paint_index_monotonic_append_fast_path() {
        let mut world = RenderWorld::new();
        let mut expected_ids = Vec::new();

        for i in 0..100 {
            let n = world.create_node(spatial(i as f32));
            assert!(world.set_panel(
                n,
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: i as u64,
                        layer: 0,
                    },
                }
            ));
            expected_ids.push(n);
        }

        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 100);
        assert!(world.order_worklist.is_empty());

        let plan = world.collect_paint_plan();
        assert_eq!(plan.len(), 100);
        for (i, draw_ref) in world.paint_index.iter().enumerate() {
            assert_eq!(draw_ref.node, expected_ids[i]);
            assert_eq!(draw_ref.kind, DrawKind::Panel);
            let slot_node = match plan[i].1 {
                PaintSlot::Panel(_, id) => id,
                _ => panic!("unexpected slot type"),
            };
            assert_eq!(draw_ref.node, slot_node);
            assert_eq!(plan[i].0.order, i as u64);
        }
    }

    #[test]
    fn paint_index_removals_only_linear_compaction() {
        let mut world = RenderWorld::new();
        let mut nodes = Vec::new();

        for i in 0..10 {
            let n = world.create_node(spatial(i as f32));
            assert!(world.set_panel(
                n,
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: i as u64,
                        layer: 0,
                    },
                }
            ));
            nodes.push(n);
        }
        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 10);

        // Remove elements at indices 2, 5, 8
        assert!(world.remove_panel(nodes[2]));
        assert!(world.remove_node(nodes[5]));
        assert!(world.remove_panel(nodes[8]));

        assert_eq!(world.order_worklist.len(), 3);
        assert!(world
            .order_worklist
            .changes
            .iter()
            .all(|(_, act)| matches!(act, OrderChangeAction::Remove)));

        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 7);
        assert!(world.order_worklist.is_empty());

        let plan = world.collect_paint_plan();
        assert_eq!(plan.len(), 7);
        for (i, &(ref key, ref slot)) in plan.iter().enumerate() {
            let slot_node = match *slot {
                PaintSlot::Panel(_, id) => id,
                _ => panic!("unexpected slot"),
            };
            assert_eq!(world.paint_index[i].node, slot_node);
            assert_eq!(world.paint_key_of(world.paint_index[i]), Some(*key));
        }
    }

    #[test]
    fn twenty_thousand_monotonic_spawns_and_zero_change_reuse() {
        let mut world = RenderWorld::new();
        let mut node_ids = Vec::with_capacity(20_000);
        for i in 0..20_000 {
            let n = world.create_node(spatial(i as f32));
            world.set_panel(
                n,
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: i as u64,
                        layer: 0,
                    },
                },
            );
            node_ids.push(n);
        }

        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 20_000);
        assert!(world.order_worklist.is_empty());

        // Steady-state frame: 20,000 spatial updates with identical keys
        for (i, &id) in node_ids.iter().enumerate() {
            let updated = spatial(i as f32 + 1.0);
            assert!(world.update_node(id, updated));
        }

        // Acceptance gate: 0 order worklist entries
        assert!(world.order_worklist.is_empty());

        // sync_paint_index is O(1) no-op
        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 20_000);
    }

    #[test]
    fn differential_paint_index_vs_collect_paint_plan_oracle() {
        let mut world = RenderWorld::new();
        let n0 = world.create_node(spatial(0.0));
        let n1 = world.create_node(spatial(1.0));
        let n2 = world.create_node(spatial(2.0));

        let run = world.create_text_run(Arc::from("hello"));

        world.set_text(
            n0,
            TextInstance {
                run,
                style: TextStyle {
                    color: [255; 4],
                    font_size: 14.0,
                    alignment: crate::TextAlign::Left,
                },
                paint_key: PaintKey { order: 50, layer: 2 },
            },
        );

        world.set_panel(
            n1,
            PanelInstance {
                style: test_panel_style(),
                paint_key: PaintKey { order: 10, layer: 0 },
            },
        );

        world.set_image(
            n2,
            ImageInstance {
                texture: crate::TextureHandle { index: 0, generation: 0 },
                resampling: Default::default(),
                paint_key: PaintKey { order: 25, layer: 1 },
            },
        );

        world.set_panel(
            n0,
            PanelInstance {
                style: test_panel_style(),
                paint_key: PaintKey { order: 5, layer: 0 },
            },
        );

        world.sync_paint_index();

        let plan = world.collect_paint_plan();
        assert_eq!(world.paint_index.len(), plan.len());

        for (i, &(ref key, ref slot)) in plan.iter().enumerate() {
            let draw_ref = world.paint_index[i];
            let slot_node = match *slot {
                PaintSlot::Panel(_, id) => {
                    assert_eq!(draw_ref.kind, DrawKind::Panel);
                    id
                }
                PaintSlot::Image(_, id) => {
                    assert_eq!(draw_ref.kind, DrawKind::Image);
                    id
                }
                PaintSlot::Text(_, id) => {
                    assert_eq!(draw_ref.kind, DrawKind::Text);
                    id
                }
            };
            assert_eq!(draw_ref.node, slot_node);
            assert_eq!(world.paint_key_of(draw_ref), Some(*key));
        }
    }

    #[test]
    fn memory_metrics_includes_paint_index() {
        let mut world = RenderWorld::new();
        let n = world.create_node(spatial(0.0));
        world.set_panel(
            n,
            PanelInstance {
                style: test_panel_style(),
                paint_key: PaintKey { order: 1, layer: 0 },
            },
        );
        world.sync_paint_index();

        let m = world.memory_metrics();
        assert_eq!(m.paint_index_len, 1);
        assert_eq!(
            m.paint_index_capacity_bytes,
            world.paint_index.capacity() * std::mem::size_of::<DrawRef>()
        );
    }

    #[test]
    fn twenty_thousand_objects_single_key_change_incremental_path() {
        let mut world = RenderWorld::new();
        let mut node_ids = Vec::with_capacity(20_000);
        for i in 0..20_000 {
            let n = world.create_node(spatial(i as f32));
            world.set_panel(
                n,
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: (i * 2) as u64,
                        layer: 0,
                    },
                },
            );
            node_ids.push(n);
        }
        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 20_000);

        // Reposition entity 10,000 from key 20,000 to key 5 (moves to near front)
        let target = node_ids[10_000];
        world.set_panel(
            target,
            PanelInstance {
                style: test_panel_style(),
                paint_key: PaintKey { order: 5, layer: 0 },
            },
        );
        assert_eq!(world.order_worklist.len(), 1);

        // Incremental sync
        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 20_000);
        assert!(world.order_worklist.is_empty());

        // Target should now be at index 3 (after order 0, 2, 4)
        assert_eq!(world.paint_index[3].node, target);
        assert_eq!(
            world.paint_key_of(world.paint_index[3]),
            Some(PaintKey { order: 5, layer: 0 })
        );

        // Differential parity against collect_paint_plan()
        let plan = world.collect_paint_plan();
        assert_eq!(world.paint_index.len(), plan.len());
        for i in 0..10 {
            let slot_node = match plan[i].1 {
                PaintSlot::Panel(_, id) => id,
                _ => panic!("unexpected slot"),
            };
            assert_eq!(world.paint_index[i].node, slot_node);
        }
    }

    #[test]
    fn twenty_thousand_objects_hundred_key_changes_bulk_path() {
        let mut world = RenderWorld::new();
        let mut node_ids = Vec::with_capacity(20_000);
        for i in 0..20_000 {
            let n = world.create_node(spatial(i as f32));
            world.set_panel(
                n,
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: i as u64,
                        layer: 0,
                    },
                },
            );
            node_ids.push(n);
        }
        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 20_000);

        // 100 key changes (K = 100 > 32 => forces bulk rebuild)
        for i in 0..100 {
            let target = node_ids[i * 200];
            world.set_panel(
                target,
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: (40_000 + i) as u64,
                        layer: 0,
                    },
                },
            );
        }
        assert_eq!(world.order_worklist.len(), 100);

        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 20_000);
        assert!(world.order_worklist.is_empty());

        // Last 100 items must be the modified ones in order
        for i in 0..100 {
            let expected_node = node_ids[i * 200];
            let actual = world.paint_index[19_900 + i];
            assert_eq!(actual.node, expected_node);
            assert_eq!(
                world.paint_key_of(actual),
                Some(PaintKey {
                    order: (40_000 + i) as u64,
                    layer: 0,
                })
            );
        }
    }

    #[test]
    fn twenty_thousand_objects_mass_despawn_linear_compaction() {
        let mut world = RenderWorld::new();
        let mut node_ids = Vec::with_capacity(20_000);
        for i in 0..20_000 {
            let n = world.create_node(spatial(i as f32));
            world.set_panel(
                n,
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: i as u64,
                        layer: 0,
                    },
                },
            );
            node_ids.push(n);
        }
        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 20_000);

        // Despawn every 4th entity (5,000 despawns)
        for i in (0..20_000).step_by(4) {
            world.remove_node(node_ids[i]);
        }
        assert_eq!(world.order_worklist.len(), 5_000);

        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 15_000);
        assert!(world.order_worklist.is_empty());

        // Verify remaining entries match collect_paint_plan()
        let plan = world.collect_paint_plan();
        assert_eq!(world.paint_index.len(), plan.len());
        assert_eq!(plan.len(), 15_000);
    }

    #[test]
    fn bulk_sort_pdqsort_vs_radix_oracle() {
        let mut world = RenderWorld::new();
        let mut pseudo_rand = 0x12345678_u64;

        let mut orders: Vec<u64> = (0..1_000).collect();
        for i in (1..orders.len()).rev() {
            pseudo_rand = pseudo_rand.wrapping_mul(6364136223846793005).wrapping_add(1);
            let j = (pseudo_rand as usize) % (i + 1);
            orders.swap(i, j);
        }

        for (i, &order) in orders.iter().enumerate() {
            let n = world.create_node(spatial(0.0));
            let layer = (i % 3) as u16;
            match layer {
                0 => {
                    world.set_panel(
                        n,
                        PanelInstance {
                            style: test_panel_style(),
                            paint_key: PaintKey { order, layer: 0 },
                        },
                    );
                }
                1 => {
                    world.set_image(
                        n,
                        ImageInstance {
                            texture: crate::TextureHandle { index: 0, generation: 0 },
                            resampling: Default::default(),
                            paint_key: PaintKey { order, layer: 1 },
                        },
                    );
                }
                _ => {
                    let run = world.create_text_run(Arc::from("t"));
                    world.set_text(
                        n,
                        TextInstance {
                            run,
                            style: TextStyle {
                                font_size: 12.0,
                                color: [255; 4],
                                alignment: crate::TextAlign::Left,
                            },
                            paint_key: PaintKey { order, layer: 2 },
                        },
                    );
                }
            }
        }

        world.sync_paint_index();

        let plan = world.collect_paint_plan();
        assert_eq!(world.paint_index.len(), plan.len());
        for (i, &(ref key, ref slot)) in plan.iter().enumerate() {
            let draw_ref = world.paint_index[i];
            let slot_node = match *slot {
                PaintSlot::Panel(_, id) => id,
                PaintSlot::Image(_, id) => id,
                PaintSlot::Text(_, id) => id,
            };
            assert_eq!(draw_ref.node, slot_node);
            assert_eq!(world.paint_key_of(draw_ref), Some(*key));
        }
    }

    #[test]
    fn iter_paint_plan_for_exact_match_with_collector() {
        let mut world = RenderWorld::new();
        let out_primary = crate::RenderOutputId::PRIMARY;
        let out_sec = crate::RenderOutputId { value: 2 };

        // Node 0: targeted to PRIMARY only
        let mut s0 = spatial(0.0);
        s0.output = crate::OutputSelector::One(out_primary);
        let n0 = world.create_node(s0);
        world.set_panel(
            n0,
            PanelInstance {
                style: test_panel_style(),
                paint_key: PaintKey { order: 10, layer: 0 },
            },
        );

        // Node 1: targeted to SECONDARY only
        let mut s1 = spatial(1.0);
        s1.output = crate::OutputSelector::One(out_sec);
        let n1 = world.create_node(s1);
        world.set_image(
            n1,
            ImageInstance {
                texture: crate::TextureHandle { index: 0, generation: 0 },
                resampling: Default::default(),
                paint_key: PaintKey { order: 20, layer: 1 },
            },
        );

        // Node 2: targeted to ALL
        let mut s2 = spatial(2.0);
        s2.output = crate::OutputSelector::All;
        let n2 = world.create_node(s2);
        let run = world.create_text_run(Arc::from("hello"));
        world.set_text(
            n2,
            TextInstance {
                run,
                style: TextStyle {
                    font_size: 14.0,
                    color: [255; 4],
                    alignment: crate::TextAlign::Left,
                },
                paint_key: PaintKey { order: 15, layer: 2 },
            },
        );

        // Node 3: targeted to PRIMARY but INVISIBLE
        let mut s3 = spatial(3.0);
        s3.visible = false;
        s3.output = crate::OutputSelector::One(out_primary);
        let n3 = world.create_node(s3);
        world.set_panel(
            n3,
            PanelInstance {
                style: test_panel_style(),
                paint_key: PaintKey { order: 5, layer: 0 },
            },
        );

        world.sync_paint_index();

        // paint_index contains all 4 drawables
        assert_eq!(world.paint_index.len(), 4);

        // PRIMARY output: should see n2 (order 15) and n0 (order 10); n3 is invisible; n1 is secondary
        let primary_collected = world.collect_paint_plan_for(out_primary);
        let primary_iterated: Vec<PaintSlot<'_>> = world.iter_paint_plan_for(out_primary).collect();

        assert_eq!(primary_iterated.len(), primary_collected.len());
        for (i, slot) in primary_iterated.iter().enumerate() {
            let iter_node = match *slot {
                PaintSlot::Panel(_, id) => id,
                PaintSlot::Image(_, id) => id,
                PaintSlot::Text(_, id) => id,
            };
            let coll_node = match primary_collected[i].1 {
                PaintSlot::Panel(_, id) => id,
                PaintSlot::Image(_, id) => id,
                PaintSlot::Text(_, id) => id,
            };
            assert_eq!(iter_node, coll_node);
        }

        // SECONDARY output: should see n2 (order 15) and n1 (order 20)
        let sec_collected = world.collect_paint_plan_for(out_sec);
        let sec_iterated: Vec<PaintSlot<'_>> = world.iter_paint_plan_for(out_sec).collect();

        assert_eq!(sec_iterated.len(), sec_collected.len());
        for (i, slot) in sec_iterated.iter().enumerate() {
            let iter_node = match *slot {
                PaintSlot::Panel(_, id) => id,
                PaintSlot::Image(_, id) => id,
                PaintSlot::Text(_, id) => id,
            };
            let coll_node = match sec_collected[i].1 {
                PaintSlot::Panel(_, id) => id,
                PaintSlot::Image(_, id) => id,
                PaintSlot::Text(_, id) => id,
            };
            assert_eq!(iter_node, coll_node);
        }
    }

    #[test]
    fn twenty_thousand_objects_randomized_keys_bulk_path() {
        let mut world = RenderWorld::new();
        let mut pseudo_rand = 0xabcdef01_u64;

        // Create 20,000 unique orders and shuffle them
        let mut orders: Vec<u64> = (0..20_000).collect();
        for i in (1..orders.len()).rev() {
            pseudo_rand = pseudo_rand.wrapping_mul(6364136223846793005).wrapping_add(1);
            let j = (pseudo_rand as usize) % (i + 1);
            orders.swap(i, j);
        }

        let mut node_ids = Vec::with_capacity(20_000);
        for i in 0..20_000 {
            let n = world.create_node(spatial(i as f32));
            world.set_panel(
                n,
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: i as u64,
                        layer: 0,
                    },
                },
            );
            node_ids.push(n);
        }
        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 20_000);

        // Now randomize all 20,000 keys (offset by 40,000 so old_key != new_key for all)
        for (i, &order) in orders.iter().enumerate() {
            world.set_panel(
                node_ids[i],
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: (40_000 + order) as u64,
                        layer: 0,
                    },
                },
            );
        }
        assert_eq!(world.order_worklist.len(), 20_000);

        let start = std::time::Instant::now();
        world.sync_paint_index();
        let duration = start.elapsed();
        // 20K bulk pdqsort using scratch buffer should complete well under 50ms
        assert!(duration.as_millis() < 50, "Bulk sort took too long: {:?}", duration);
        assert_eq!(world.paint_index.len(), 20_000);
        assert!(world.order_worklist.is_empty());

        // Parity check against collect_paint_plan()
        let plan = world.collect_paint_plan();
        assert_eq!(world.paint_index.len(), plan.len());
        for (i, &(ref key, ref slot)) in plan.iter().enumerate() {
            let slot_node = match *slot {
                PaintSlot::Panel(_, id) => id,
                _ => panic!("unexpected slot"),
            };
            assert_eq!(world.paint_index[i].node, slot_node);
            assert_eq!(world.paint_key_of(world.paint_index[i]), Some(*key));
        }
    }

    #[test]
    fn twenty_thousand_objects_mass_despawn_and_respawn_cycle() {
        let mut world = RenderWorld::new();
        let mut node_ids = Vec::with_capacity(20_000);
        for i in 0..20_000 {
            let n = world.create_node(spatial(i as f32));
            world.set_panel(
                n,
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: i as u64,
                        layer: 0,
                    },
                },
            );
            node_ids.push(n);
        }
        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 20_000);

        // Despawn 10,000 objects (every even index)
        for i in (0..20_000).step_by(2) {
            world.remove_node(node_ids[i]);
        }
        assert_eq!(world.order_worklist.len(), 10_000);

        let despawn_start = std::time::Instant::now();
        world.sync_paint_index();
        let despawn_dur = despawn_start.elapsed();
        // Linear compaction pass retain should complete in < 20ms
        assert!(despawn_dur.as_millis() < 20, "Linear compaction took too long: {:?}", despawn_dur);
        assert_eq!(world.paint_index.len(), 10_000);
        assert!(world.order_worklist.is_empty());

        // Monotonic respawn: spawn 5,000 new objects with keys > last key in index
        for i in 0..5_000 {
            let n = world.create_node(spatial(i as f32));
            world.set_panel(
                n,
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: (30_000 + i) as u64,
                        layer: 0,
                    },
                },
            );
        }
        assert_eq!(world.order_worklist.len(), 5_000);

        let respawn_start = std::time::Instant::now();
        world.sync_paint_index();
        let respawn_dur = respawn_start.elapsed();
        // Monotonic append fast path should complete in < 20ms
        assert!(respawn_dur.as_millis() < 20, "Monotonic append took too long: {:?}", respawn_dur);
        assert_eq!(world.paint_index.len(), 15_000);
        assert!(world.order_worklist.is_empty());

        let plan = world.collect_paint_plan();
        assert_eq!(world.paint_index.len(), plan.len());
        assert_eq!(plan.len(), 15_000);
    }

    #[test]
    fn layer_changes_and_duplicate_keys_deterministic_tie_breaker() {
        let mut world = RenderWorld::new();
        // Create 4 nodes with identical PaintKey { order: 10, layer: 0 }
        let n0 = world.create_node(spatial(0.0));
        let n1 = world.create_node(spatial(1.0));
        let n2 = world.create_node(spatial(2.0));
        let n3 = world.create_node(spatial(3.0));

        world.set_panel(
            n0,
            PanelInstance {
                style: test_panel_style(),
                paint_key: PaintKey {
                    order: 10,
                    layer: 0,
                },
            },
        );
        world.set_panel(
            n1,
            PanelInstance {
                style: test_panel_style(),
                paint_key: PaintKey {
                    order: 10,
                    layer: 0,
                },
            },
        );
        world.set_panel(
            n2,
            PanelInstance {
                style: test_panel_style(),
                paint_key: PaintKey {
                    order: 10,
                    layer: 0,
                },
            },
        );
        world.set_panel(
            n3,
            PanelInstance {
                style: test_panel_style(),
                paint_key: PaintKey {
                    order: 10,
                    layer: 0,
                },
            },
        );

        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 4);

        // Tie-breaker must sort by node id (n0 < n1 < n2 < n3)
        assert_eq!(world.paint_index[0].node, n0);
        assert_eq!(world.paint_index[1].node, n1);
        assert_eq!(world.paint_index[2].node, n2);
        assert_eq!(world.paint_index[3].node, n3);

        // Now change layer on n1 to layer 1 (must move behind n0, n2, n3)
        world.set_panel(
            n1,
            PanelInstance {
                style: test_panel_style(),
                paint_key: PaintKey {
                    order: 10,
                    layer: 1,
                },
            },
        );
        world.sync_paint_index();

        assert_eq!(world.paint_index[0].node, n0);
        assert_eq!(world.paint_index[1].node, n2);
        assert_eq!(world.paint_index[2].node, n3);
        assert_eq!(world.paint_index[3].node, n1);

        // Compare against iter_paint_plan_for
        let iter_nodes: Vec<crate::RenderNodeId> = world
            .iter_paint_plan_for(crate::RenderOutputId::PRIMARY)
            .map(|slot| match slot {
                PaintSlot::Panel(_, id) => id,
                PaintSlot::Image(_, id) => id,
                PaintSlot::Text(_, id) => id,
            })
            .collect();
        assert_eq!(iter_nodes, vec![n0, n2, n3, n1]);
    }

    #[test]
    fn slot_recycling_and_order_rebasing_safe_from_stale_references() {
        let mut world = RenderWorld::new();
        let mut nodes = Vec::new();
        for i in 0..100 {
            let n = world.create_node(spatial(i as f32));
            world.set_panel(
                n,
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: i as u64,
                        layer: 0,
                    },
                },
            );
            nodes.push(n);
        }
        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 100);

        // Despawn first 50 nodes
        for i in 0..50 {
            world.remove_node(nodes[i]);
        }
        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 50);

        // Spawn 50 new nodes into recycled slots (generation > 0)
        let mut recycled_nodes = Vec::new();
        for i in 0..50 {
            let n = world.create_node(spatial((200 + i) as f32));
            assert_ne!(n.generation, 0, "Slot must be recycled");
            world.set_panel(
                n,
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: (200 + i) as u64,
                        layer: 0,
                    },
                },
            );
            recycled_nodes.push(n);
        }
        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 100);

        // Trigger rebase_creation_orders covering all 100 live nodes
        let mut snapshot = Vec::new();
        world.nodes.collect_creation_orders(&mut snapshot);
        snapshot.sort_by_key(|&(_, old_order)| old_order);
        let rebase_pairs: Vec<(crate::RenderNodeId, u32)> = snapshot
            .iter()
            .enumerate()
            .map(|(idx, &(id, _))| (id, (500 + idx) as u32))
            .collect();
        let next = (500 + rebase_pairs.len()) as u32;
        assert!(world.rebase_creation_orders(&rebase_pairs, next));
        assert!(world.order_worklist.needs_bulk_rebuild);

        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 100);

        // Ensure no stale references: all draw refs must be live
        for draw_ref in &world.paint_index {
            assert!(world.is_drawable_live(*draw_ref));
        }

        let plan = world.collect_paint_plan();
        assert_eq!(world.paint_index.len(), plan.len());
        for (i, &(ref key, ref slot)) in plan.iter().enumerate() {
            let slot_node = match *slot {
                PaintSlot::Panel(_, id) => id,
                _ => panic!("unexpected slot"),
            };
            assert_eq!(world.paint_index[i].node, slot_node);
            assert_eq!(world.paint_key_of(world.paint_index[i]), Some(*key));
        }
    }

    #[test]
    fn acceptance_matrix_latency_measurements() {
        let mut world = RenderWorld::new();
        let mut node_ids = Vec::with_capacity(20_000);
        for i in 0..20_000 {
            let n = world.create_node(spatial(i as f32));
            world.set_panel(
                n,
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: (i * 2) as u64,
                        layer: 0,
                    },
                },
            );
            node_ids.push(n);
        }
        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 20_000);

        // 1. Zero ordering work (20K unchanged / moving objects)
        for (i, &id) in node_ids.iter().enumerate() {
            world.update_node(id, spatial(i as f32 + 5.0));
        }
        let t0 = std::time::Instant::now();
        world.sync_paint_index();
        let dur_zero = t0.elapsed();
        println!(
            "AOT Render Order Benchmark: 20K unchanged / moving: {:?}",
            dur_zero
        );
        assert!(
            dur_zero.as_micros() < 500,
            "Zero-work path should be near-instant: {:?}",
            dur_zero
        );

        // 2. 1 key change (Incremental path)
        world.set_panel(
            node_ids[10_000],
            PanelInstance {
                style: test_panel_style(),
                paint_key: PaintKey {
                    order: 7,
                    layer: 0,
                },
            },
        );
        let t1 = std::time::Instant::now();
        world.sync_paint_index();
        let dur_incr = t1.elapsed();
        println!(
            "AOT Render Order Benchmark: 20K objects, 1 key change (incremental): {:?}",
            dur_incr
        );
        assert!(
            dur_incr.as_micros() < 500,
            "Incremental path took too long: {:?}",
            dur_incr
        );

        // 3. 100 key changes (Bulk path)
        for i in 0..100 {
            world.set_panel(
                node_ids[i * 150],
                PanelInstance {
                    style: test_panel_style(),
                    paint_key: PaintKey {
                        order: (50_000 + i) as u64,
                        layer: 0,
                    },
                },
            );
        }
        let t2 = std::time::Instant::now();
        world.sync_paint_index();
        let dur_bulk100 = t2.elapsed();
        println!(
            "AOT Render Order Benchmark: 20K objects, 100 key changes (bulk): {:?}",
            dur_bulk100
        );
        assert!(
            dur_bulk100.as_millis() < 25,
            "Bulk path took too long: {:?}",
            dur_bulk100
        );

        // 4. Mass despawn (5,000 despawns via linear compaction)
        for i in (0..20_000).step_by(4) {
            world.remove_node(node_ids[i]);
        }
        let t3 = std::time::Instant::now();
        world.sync_paint_index();
        let dur_despawn = t3.elapsed();
        println!(
            "AOT Render Order Benchmark: 20K objects, 5K despawns (linear compaction): {:?}",
            dur_despawn
        );
        assert!(
            dur_despawn.as_millis() < 25,
            "Linear compaction took too long: {:?}",
            dur_despawn
        );
        assert_eq!(world.paint_index.len(), 15_000);
    }

    #[test]
    fn apply_delta_node_removal_without_layer_removals_compacts_paint_index() {
        let mut world = RenderWorld::new();
        let tex = world.create_texture(TextureMeta {
            format: crate::TextureFormat::Bgra8Unorm,
            width: 2,
            height: 2,
            opaque: true,
        });
        let a = world.create_node(SpatialRecord {
            x: 0.0,
            y: 0.0,
            w: 4,
            h: 4,
            bounds: Bounds {
                min_x: 0.0,
                min_y: 0.0,
                max_x: 4.0,
                max_y: 4.0,
            },
            visible: true,
            spawn_order: 0,
            output: OutputSelector::All,
        });
        let b = world.create_node(SpatialRecord {
            x: 10.0,
            y: 0.0,
            w: 4,
            h: 4,
            bounds: Bounds {
                min_x: 10.0,
                min_y: 0.0,
                max_x: 14.0,
                max_y: 4.0,
            },
            visible: true,
            spawn_order: 0,
            output: OutputSelector::All,
        });
        assert!(world.set_image(
            a,
            ImageInstance {
                texture: tex,
                resampling: Default::default(),
                paint_key: PaintKey { order: 0, layer: 1 },
            },
        ));
        assert!(world.set_image(
            b,
            ImageInstance {
                texture: tex,
                resampling: Default::default(),
                paint_key: PaintKey { order: 1, layer: 1 },
            },
        ));
        world.sync_paint_index();
        assert_eq!(world.paint_index.len(), 2);

        // Apply a delta that removes `a` via `nodes_removed` (omitting `images_removed`)
        // while simultaneously adding node `c` via `nodes_created` + `images_set`.
        let c = crate::RenderNodeId {
            index: 2,
            generation: 0,
        };
        let mut delta = RenderDelta::default();
        delta.nodes_removed.push(a);
        delta.nodes_created.push((
            c,
            SpatialRecord {
                x: 20.0,
                y: 0.0,
                w: 4,
                h: 4,
                bounds: Bounds {
                    min_x: 20.0,
                    min_y: 0.0,
                    max_x: 24.0,
                    max_y: 4.0,
                },
                visible: true,
                spawn_order: 2,
                output: OutputSelector::All,
            },
        ));
        delta.images_set.push((
            c,
            ImageInstance {
                texture: tex,
                resampling: Default::default(),
                paint_key: PaintKey { order: 2, layer: 1 },
            },
        ));
        world.apply_delta(&delta);

        assert_eq!(world.paint_index.len(), 2);
        assert!(world.nodes.get(a).is_none());
        assert_eq!(world.paint_index[0].node, b);
        assert_eq!(world.paint_index[1].node, c);
    }
}
