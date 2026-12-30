//! Counts the memory that a thread uses, so that a jq expression can be stopped before it takes all
//! of the computer's. See [`crate::jq`].

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static USED: Cell<isize> = const { Cell::new(0) };
}

/// The allocator of the system, with a count. A program that has the worker inside it should use it
/// too: `#[global_allocator] static ALLOCATOR: graphpg_worker::memory::Counted = …::Counted;`
pub struct Counted;

fn add(bytes: isize) {
    // Not there any more while a thread ends
    let _ = USED.try_with(|used| used.set(used.get().wrapping_add(bytes)));
}

/// Bytes that this thread took and has not given back; 0 without [`Counted`]. It can be negative,
/// as memory may be given back by another thread. Only the difference between two calls matters.
pub(crate) fn used() -> isize {
    USED.with(Cell::get)
}

// SAFETY: everything is passed on to the allocator of the system, unchanged.
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        add(layout.size() as isize);
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        add(layout.size() as isize);
        System.alloc_zeroed(layout)
    }

    unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
        add(-(layout.size() as isize));
        System.dealloc(memory, layout);
    }

    unsafe fn realloc(&self, memory: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        add(size as isize - layout.size() as isize);
        System.realloc(memory, layout, size)
    }
}

#[cfg(test)]
#[global_allocator]
static ALLOCATOR: Counted = Counted;
