//! A line in the log now and then that says what the window's memory is made of.
//!
//! The window's heap is shared with FFmpeg, libplacebo and the graphics driver,
//! and from outside nobody can tell whose a block is. Test builds count what the
//! window's own code holds; the rest of the heap belongs to the others.

use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::alloc::System;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use siphon_shared::riffle::DEBUG_ID;

/// The bytes our own code holds. Zero in a normal build.
static HELD: AtomicUsize = AtomicUsize::new(0);

/// The system's allocator, which counts what it gives out in a test build.
pub struct Counted;

// SAFETY: every call goes to the system's allocator as it came in, which keeps
// the contract; counting neither allocates nor unwinds.
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `alloc`.
        let block = unsafe { System.alloc(layout) };
        if DEBUG_ID && !block.is_null() {
            HELD.fetch_add(layout.size(), Ordering::Relaxed);
        }
        block
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `alloc_zeroed`.
        let block = unsafe { System.alloc_zeroed(layout) };
        if DEBUG_ID && !block.is_null() {
            HELD.fetch_add(layout.size(), Ordering::Relaxed);
        }
        block
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        if DEBUG_ID {
            HELD.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: the caller keeps the contract of `dealloc`.
        unsafe { System.dealloc(block, layout) }
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `realloc`.
        let moved = unsafe { System.realloc(block, layout, new_size) };
        if DEBUG_ID && !moved.is_null() {
            HELD.fetch_add(new_size, Ordering::Relaxed);
            HELD.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        moved
    }
}

/// Writes the line every ten minutes, and once a minute after the start.
#[cfg(windows)]
pub fn start() {
    use std::time::Duration;

    let spawned = std::thread::Builder::new()
        .name("memory log".to_owned())
        .spawn(|| {
            std::thread::sleep(Duration::from_mins(1));
            loop {
                write();
                std::thread::sleep(Duration::from_mins(10));
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(target: "ui", "no memory lines in the log: {error}");
    }
}

#[cfg(windows)]
fn write() {
    use windows_sys::Win32::System::Memory::GetProcessHeap;
    use windows_sys::Win32::System::Memory::HEAP_SUMMARY;
    use windows_sys::Win32::System::Memory::HeapSummary;
    use windows_sys::Win32::System::ProcessStatus::K32GetProcessMemoryInfo;
    use windows_sys::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut process = PROCESS_MEMORY_COUNTERS::default();
    let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: always sound; it returns a constant.
    let this = unsafe { GetCurrentProcess() };
    // SAFETY: the pseudo-handle names this process, and `process` is as large as
    // `size` says.
    let known = unsafe { K32GetProcessMemoryInfo(this, &raw mut process, size) };

    let mut heap = HEAP_SUMMARY {
        cb: size_of::<HEAP_SUMMARY>() as u32,
        ..HEAP_SUMMARY::default()
    };
    // SAFETY: always sound; the process has a heap for as long as it runs.
    let default_heap = unsafe { GetProcessHeap() };
    // SAFETY: the heap is alive, and `heap` says its own size.
    let summed = unsafe { HeapSummary(default_heap, 0, &raw mut heap) };
    if known == 0 || summed == 0 {
        let error = std::io::Error::last_os_error();
        tracing::debug!(target: "ui", "no memory figures: {error}");
        return;
    }
    let mib = |bytes: usize| bytes >> 20;
    let ours = DEBUG_ID.then(|| mib(HELD.load(Ordering::Relaxed)));
    tracing::info!(
        target: "ui",
        private = mib(process.PagefileUsage),
        resident = mib(process.WorkingSetSize),
        heap = mib(heap.cbCommitted),
        heap_used = mib(heap.cbAllocated),
        ours,
        "memory in MiB"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_held_is_counted_and_given_back() {
        // Other tests allocate beside this one, so the block is far larger than
        // what they hold.
        const BLOCK: usize = 1 << 28;
        let before = HELD.load(Ordering::Relaxed);
        let mut block = Vec::<u8>::with_capacity(BLOCK);
        block.reserve_exact(BLOCK + BLOCK / 2);
        let held = HELD.load(Ordering::Relaxed);
        assert!(held > before + BLOCK, "{before} to {held}");
        drop(block);
        assert!(HELD.load(Ordering::Relaxed) < before + BLOCK);
    }
}
