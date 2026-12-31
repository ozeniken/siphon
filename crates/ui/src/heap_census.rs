//! Which small blocks fill the process heap, and whose they are. In test builds
//! only: it holds the heap while it counts.

use std::ffi::c_void;
use std::fmt::Write as _;
use std::time::Instant;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::Memory::HeapLock;
use windows_sys::Win32::System::Memory::HeapUnlock;
use windows_sys::Win32::System::Memory::HeapWalk;
use windows_sys::Win32::System::Memory::PROCESS_HEAP_ENTRY;
use windows_sys::Win32::System::ProcessStatus::K32EnumProcessModules;
use windows_sys::Win32::System::ProcessStatus::K32GetModuleBaseNameW;
use windows_sys::Win32::System::ProcessStatus::K32GetModuleInformation;
use windows_sys::Win32::System::ProcessStatus::MODULEINFO;

use crate::memory_log::CLASSES;
use crate::memory_log::class_of;
use crate::memory_log::ours;

/// `PROCESS_HEAP_ENTRY_BUSY`.
const BUSY: u16 = 4;
/// Every how many blocks of a class one is looked into.
const EVERY: usize = 32;
/// Classes with fewer blocks than this are left out of the log.
const MANY: usize = 10_000;

struct Module {
    start: usize,
    end: usize,
    name: String,
}

/// The programs and libraries loaded here, by address.
fn modules(process: HANDLE) -> Vec<Module> {
    let mut handles: Vec<HMODULE> = vec![std::ptr::null_mut(); 1024];
    let mut needed = 0;
    let size = size_of_val(handles.as_slice()) as u32;
    // SAFETY: `handles` is as large as `size` says.
    let known =
        unsafe { K32EnumProcessModules(process, handles.as_mut_ptr(), size, &raw mut needed) };
    if known == 0 {
        return Vec::new();
    }
    handles.truncate(needed as usize / size_of::<HMODULE>());
    let mut modules: Vec<Module> = handles
        .into_iter()
        .filter_map(|handle| {
            let mut info = MODULEINFO::default();
            let size = size_of::<MODULEINFO>() as u32;
            // SAFETY: `info` is as large as `size` says.
            let known = unsafe { K32GetModuleInformation(process, handle, &raw mut info, size) };
            let mut name = [0_u16; 64];
            // SAFETY: `name` is as long as said.
            let length = unsafe {
                K32GetModuleBaseNameW(process, handle, name.as_mut_ptr(), name.len() as u32)
            };
            let start = info.lpBaseOfDll as usize;
            (known != 0).then(|| Module {
                start,
                end: start + info.SizeOfImage as usize,
                name: String::from_utf16_lossy(&name[..length as usize]),
            })
        })
        .collect();
    modules.sort_by_key(|module| module.start);
    modules
}

/// The place in `modules` that `address` is in.
fn module_of(modules: &[Module], address: usize) -> Option<usize> {
    let after = modules.partition_point(|module| module.start <= address);
    let index = after.checked_sub(1)?;
    (address < modules[index].end).then_some(index)
}

/// A block's first pointer into a program or library: for an object, its method
/// table, which tells what it is.
fn mark(modules: &[Module], block: *const c_void, size: usize) -> Option<(usize, usize)> {
    (0..size / size_of::<usize>()).find_map(|index| {
        // SAFETY: inside a busy block, which cannot be freed while the heap is
        // locked. Its owner may be writing to it, so it is read as volatile.
        let word = unsafe { block.cast::<usize>().add(index).read_volatile() };
        let module = module_of(modules, word)?;
        Some((module, word - modules[module].start))
    })
}

/// Counts the blocks of `heap` and writes a line for each class with many.
pub fn write(process: HANDLE, heap: HANDLE) {
    let modules = modules(process);
    let started = Instant::now();
    let mut counts = [0_usize; CLASSES];
    // Nothing may be allocated while the heap is locked.
    let mut marks: Vec<(usize, Option<(usize, usize)>)> = Vec::with_capacity(1 << 18);
    // SAFETY: a live heap, unlocked below.
    if unsafe { HeapLock(heap) } == 0 {
        return;
    }
    let mut entry = PROCESS_HEAP_ENTRY::default();
    // SAFETY: a live heap that is locked, and an entry only this loop uses.
    while unsafe { HeapWalk(heap, &raw mut entry) } != 0 {
        if entry.wFlags & BUSY == 0 {
            continue;
        }
        let size = entry.cbData as usize;
        let class = class_of(size);
        counts[class] += 1;
        if class + 1 < CLASSES
            && counts[class].is_multiple_of(EVERY)
            && marks.len() < marks.capacity()
        {
            marks.push((class, mark(&modules, entry.lpData, size)));
        }
    }
    // SAFETY: locked above, by this thread.
    unsafe { HeapUnlock(heap) };
    let took = started.elapsed();
    marks.sort_unstable();

    for (class, &count) in counts.iter().enumerate() {
        let (held, most) = ours(class);
        if count < MANY && most < MANY {
            continue;
        }
        let from = marks.partition_point(|(of, _)| *of < class);
        let to = marks.partition_point(|(of, _)| *of <= class);
        let mut kinds: Vec<(usize, Option<(usize, usize)>)> = marks[from..to]
            .chunk_by(|a, b| a == b)
            .map(|same| (same.len() * EVERY, same[0].1))
            .collect();
        kinds.sort_unstable_by(|a, b| b.cmp(a));
        let mut kinds_text = String::new();
        for (blocks, kind) in kinds.into_iter().take(6) {
            let _ = match kind {
                Some((module, at)) => {
                    write!(kinds_text, "{blocks} {}+{at:#x}, ", modules[module].name)
                }
                None => write!(kinds_text, "{blocks} unknown, "),
            };
        }
        tracing::info!(
            target: "ui",
            block = class * 16,
            count,
            ours = held,
            ours_at_most = most,
            kinds = kinds_text,
            ?took,
            "heap blocks"
        );
    }
}
