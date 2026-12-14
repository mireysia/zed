//! A prototype of an allocator for the multithreaded build: free lists of small blocks, split
//! into shards that threads rarely share, in front of std's allocator.
//!
//! With atomics, std's allocator on wasm32-unknown-unknown (dlmalloc) takes one global lock for
//! every allocation and free, and spins on it, since the main thread may not wait. Workers that
//! allocate at the same time serialize on that lock and burn their time spinning. Here, a thread
//! allocates and frees small blocks in the shard of its stack, under that shard's own lock, and
//! only goes to std's allocator to carve a new chunk.
//!
//! Thread-local storage can't hold the free lists: wasm-bindgen allocates a new worker's stack
//! and thread-local storage before setting them up, so the first allocations of a thread would
//! read another thread's. The shard comes from the address of the stack instead: each worker's
//! stack is a separate allocation.
//!
//! A shard that keeps too many free blocks of a class hands a batch to a list that all shards
//! draw from before carving: a thread that frees what another allocated doesn't make the memory
//! grow without end. Small blocks never go back to std's allocator: a wasm memory never shrinks
//! anyway.
//!
//! **This is a measurement, not the allocator to ship.** It only exists to show what std's
//! allocator costs the multithreaded web client, and only the benchmarks build it, behind the
//! `thread-cache-allocator` feature. Before the multithreaded client is served by default, a clean
//! allocator replaces it, written to the state of the art and to WebAssembly's own model rather
//! than around today's gaps:
//!
//! - the threads proposal (shared memory, atomics), with `memory.atomic.wait32` only off the
//!   browser's main thread, and wasm-bindgen's thread model;
//! - real per-thread caches, as mimalloc's or jemalloc's, once thread-local storage is usable from
//!   the first allocation of a thread (by wasm-bindgen, or by the shared-everything threads
//!   proposal), instead of shards picked by stack address;
//! - giving memory back where WebAssembly allows it (the memory control proposal, such as
//!   `memory.discard`), and large blocks that don't go through one global lock;
//! - tests under load and fuzzing, and the benchmarks of this crate as its yardstick.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::UnsafeCell,
    ptr,
    sync::atomic::{AtomicBool, Ordering},
};

/// The block sizes, in bytes. Every class is a multiple of 16, the largest alignment served here.
const CLASSES: [usize; 12] = [
    16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768,
];
const MAX_ALIGNMENT: usize = 16;
const SHARDS: usize = 64;
/// The most blocks that move between a shard and the overflow list at once.
const BATCH: usize = 64;
/// The bytes that move at once: fewer blocks of the large classes.
const BATCH_BYTES: usize = 64 * 1024;
/// The size of the chunks carved into blocks, from std's allocator.
const CHUNK: usize = 256 * 1024;

/// How many blocks of `class` move at once.
fn batch_length(class: usize) -> usize {
    (BATCH_BYTES / CLASSES[class]).clamp(4, BATCH)
}

/// Free lists, one per class, threaded through the free blocks themselves: each one starts with a
/// pointer to the next.
struct FreeLists {
    heads: [*mut u8; CLASSES.len()],
    lengths: [usize; CLASSES.len()],
}

impl FreeLists {
    const fn new() -> Self {
        Self {
            heads: [ptr::null_mut(); CLASSES.len()],
            lengths: [0; CLASSES.len()],
        }
    }

    /// # Safety
    ///
    /// `block` is a free block of `class`, owned by no one else.
    unsafe fn push(&mut self, class: usize, block: *mut u8) {
        unsafe { block.cast::<*mut u8>().write(self.heads[class]) };
        self.heads[class] = block;
        self.lengths[class] += 1;
    }

    fn pop(&mut self, class: usize) -> Option<*mut u8> {
        let block = self.heads[class];
        if block.is_null() {
            return None;
        }
        // SAFETY: a block in a list starts with the pointer to the next one.
        self.heads[class] = unsafe { block.cast::<*mut u8>().read() };
        self.lengths[class] -= 1;
        Some(block)
    }
}

/// Free lists behind a spin lock. The lock is held for a few pointer moves, never while calling
/// std's allocator, and never with another lock.
struct Locked {
    locked: AtomicBool,
    lists: UnsafeCell<FreeLists>,
}

// SAFETY: `lists` is only touched with `locked` held, and free blocks belong to no thread.
unsafe impl Send for Locked {}
// SAFETY: as above.
unsafe impl Sync for Locked {}

impl Locked {
    const fn new() -> Self {
        Self {
            locked: AtomicBool::new(false),
            lists: UnsafeCell::new(FreeLists::new()),
        }
    }

    fn with<R>(&self, f: impl FnOnce(&mut FreeLists) -> R) -> R {
        let mut backoff = 1u32;
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            for _ in 0..backoff {
                std::hint::spin_loop();
            }
            backoff = (backoff * 2).min(256);
        }
        // SAFETY: the lock is held.
        let result = f(unsafe { &mut *self.lists.get() });
        self.locked.store(false, Ordering::Release);
        result
    }
}

pub struct ThreadCacheAllocator {
    shards: [Locked; SHARDS],
    overflow: Locked,
}

impl ThreadCacheAllocator {
    pub const fn new() -> Self {
        Self {
            shards: [const { Locked::new() }; SHARDS],
            overflow: Locked::new(),
        }
    }

    /// The shard of the calling thread: from the address of its stack, by 64 KiB, so that a
    /// thread keeps its shard as its stack moves, and threads rarely share one.
    fn shard(&self) -> &Locked {
        let marker = 0u8;
        let stack_page = std::hint::black_box(&marker) as *const u8 as usize >> 16;
        let hash = stack_page.wrapping_mul(0x9E37_79B9) >> 7;
        &self.shards[hash % SHARDS]
    }

    /// A block of `class` from the overflow list, or from a new chunk whose other blocks go to
    /// `shard`.
    fn refill(&self, class: usize, shard: &Locked) -> *mut u8 {
        let mut batch = [ptr::null_mut(); BATCH];
        let taken = self.overflow.with(|lists| {
            let mut taken = 0;
            while taken < batch_length(class) {
                let Some(block) = lists.pop(class) else {
                    break;
                };
                batch[taken] = block;
                taken += 1;
            }
            taken
        });
        if taken > 0 {
            shard.with(|lists| {
                for &block in &batch[1..taken] {
                    // SAFETY: the blocks came off the overflow list: free, and now this shard's.
                    unsafe { lists.push(class, block) };
                }
            });
            return batch[0];
        }

        let Ok(chunk_layout) = Layout::from_size_align(CHUNK, MAX_ALIGNMENT) else {
            return ptr::null_mut();
        };
        // SAFETY: a valid, nonzero layout.
        let chunk = unsafe { System.alloc(chunk_layout) };
        if chunk.is_null() {
            return chunk;
        }
        let size = CLASSES[class];
        shard.with(|lists| {
            for offset in (size..CHUNK / size * size).step_by(size) {
                // SAFETY: each block lies within the new chunk, which nothing else owns.
                unsafe { lists.push(class, chunk.add(offset)) };
            }
        });
        chunk
    }
}

impl Default for ThreadCacheAllocator {
    fn default() -> Self {
        Self::new()
    }
}

fn class_index(layout: Layout) -> Option<usize> {
    if layout.align() > MAX_ALIGNMENT {
        return None;
    }
    let size = layout.size().max(layout.align());
    CLASSES.iter().position(|&class| size <= class)
}

// SAFETY: a block is in at most one free list, and handed out once until freed; large or
// overaligned layouts go to std's allocator, which also frees them.
unsafe impl GlobalAlloc for ThreadCacheAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Some(class) = class_index(layout) else {
            return unsafe { System.alloc(layout) };
        };
        let shard = self.shard();
        match shard.with(|lists| lists.pop(class)) {
            Some(block) => block,
            None => self.refill(class, shard),
        }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        let Some(class) = class_index(layout) else {
            return unsafe { System.dealloc(block, layout) };
        };
        let mut batch = [ptr::null_mut(); BATCH];
        let handed = self.shard().with(|lists| {
            // SAFETY: the caller frees the block, which no one else owns.
            unsafe { lists.push(class, block) };
            // A shard hands a batch over once it keeps four batches.
            if lists.lengths[class] <= 4 * batch_length(class) {
                return 0;
            }
            let mut handed = 0;
            while handed < batch_length(class) {
                let Some(block) = lists.pop(class) else {
                    break;
                };
                batch[handed] = block;
                handed += 1;
            }
            handed
        });
        if handed > 0 {
            self.overflow.with(|lists| {
                for &block in &batch[..handed] {
                    // SAFETY: the blocks came off the shard's list: free.
                    unsafe { lists.push(class, block) };
                }
            });
        }
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let Ok(new_layout) = Layout::from_size_align(new_size, layout.align()) else {
            return ptr::null_mut();
        };
        match (class_index(layout), class_index(new_layout)) {
            (Some(class), Some(new_class)) if class == new_class => block,
            (None, None) => unsafe { System.realloc(block, layout, new_size) },
            _ => {
                let new_block = unsafe { self.alloc(new_layout) };
                if !new_block.is_null() {
                    let copied = layout.size().min(new_size);
                    unsafe {
                        ptr::copy_nonoverlapping(block, new_block, copied);
                        self.dealloc(block, layout);
                    }
                }
                new_block
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashSet, sync::Arc};

    #[test]
    fn hands_out_distinct_blocks_across_threads() {
        let allocator = Arc::new(ThreadCacheAllocator::new());
        let threads = (0..4)
            .map(|thread| {
                let allocator = allocator.clone();
                std::thread::spawn(move || {
                    let mut live = Vec::new();
                    for round in 0..5000usize {
                        let size = 1 + (round * 7919 + thread * 104_729) % 3000;
                        let layout = Layout::from_size_align(size, 8).expect("valid layout");
                        let block = unsafe { allocator.alloc(layout) };
                        assert!(!block.is_null());
                        assert_eq!(block as usize % 8, 0);
                        unsafe { block.write_bytes(thread as u8, size) };
                        live.push((block as usize, layout));
                        if live.len() > 50 {
                            let (block, layout) = live.swap_remove(round % 50);
                            let bytes = unsafe {
                                std::slice::from_raw_parts(block as *const u8, layout.size())
                            };
                            assert!(bytes.iter().all(|&byte| byte == thread as u8));
                            unsafe { allocator.dealloc(block as *mut u8, layout) };
                        }
                    }
                    for (block, layout) in &live {
                        let bytes = unsafe {
                            std::slice::from_raw_parts(*block as *const u8, layout.size())
                        };
                        assert!(bytes.iter().all(|&byte| byte == thread as u8));
                    }
                    live
                })
            })
            .collect::<Vec<_>>();
        // Every thread ended before any block is freed: a block freed earlier could be handed to
        // a thread still running.
        let blocks = threads
            .into_iter()
            .flat_map(|thread| thread.join().expect("the thread panicked"))
            .collect::<Vec<_>>();
        let mut all_blocks = HashSet::new();
        for (block, _) in &blocks {
            assert!(all_blocks.insert(*block), "two threads hold the same block");
        }
        for (block, layout) in blocks {
            unsafe { allocator.dealloc(block as *mut u8, layout) };
        }
    }

    #[test]
    fn frees_from_another_thread_come_back() {
        let allocator = Arc::new(ThreadCacheAllocator::new());
        let layout = Layout::from_size_align(100, 8).expect("valid layout");
        for _ in 0..20 {
            let blocks = (0..1000)
                .map(|_| unsafe { allocator.alloc(layout) } as usize)
                .collect::<Vec<_>>();
            let freeing = allocator.clone();
            std::thread::spawn(move || {
                for block in blocks {
                    unsafe { freeing.dealloc(block as *mut u8, layout) };
                }
            })
            .join()
            .expect("the thread panicked");
        }
        // The other thread's shard handed its surplus over: the overflow list holds blocks of
        // the class, which refills take before carving new chunks.
        let class = class_index(layout).expect("a small class");
        let overflowing = allocator.overflow.with(|lists| lists.lengths[class]);
        assert!(overflowing > 0);
    }

    #[test]
    fn reallocates_within_and_across_classes() {
        let allocator = ThreadCacheAllocator::new();
        let layout = Layout::from_size_align(20, 4).expect("valid layout");
        let wider = Layout::from_size_align(30, 4).expect("valid layout");
        let large = Layout::from_size_align(5000, 4).expect("valid layout");
        unsafe {
            let block = allocator.alloc(layout);
            block.write_bytes(7, 20);
            // 20 and 30 bytes share the 32-byte class.
            assert_eq!(allocator.realloc(block, layout, 30), block);
            let grown = allocator.realloc(block, wider, 5000);
            assert!(
                std::slice::from_raw_parts(grown, 20)
                    .iter()
                    .all(|&byte| byte == 7)
            );
            allocator.dealloc(grown, large);
        }
    }
}
