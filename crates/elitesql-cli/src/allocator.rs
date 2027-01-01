//! The memory allocator of the command line and the server, and what it reports.
//!
//! On Linux it is jemalloc, with what stays kept apart from what passes. A
//! write leaves small blocks behind, the committed versions, that live until
//! the next consolidation; a read allocates a great deal and frees all of it.
//! When both share pages, each page a read has emptied is still held by a few
//! of those blocks and never returns to the system. So writes allocate in an
//! arena of their own, and reads in others, which empty completely.
//!
//! glibc offers no such choice. Its arenas kept several times what was in use,
//! and capping them made threads wait for each other. Other systems keep their
//! own allocator, and so do the library and the Python extension, which run
//! inside somebody else's process.

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod imp {
    use std::cell::Cell;
    use std::ffi::{c_char, CStr};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::OnceLock;
    use tikv_jemalloc_ctl::{epoch, raw, stats};

    use super::Lifetime;

    #[global_allocator]
    static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

    /// A `Sync` pointer with the layout of C's `const char *`.
    #[repr(transparent)]
    pub struct Conf(*const c_char);
    // SAFETY: it points to an immutable string literal.
    unsafe impl Sync for Conf {}

    /// Read by jemalloc when the process starts. Its own threads return freed
    /// pages to the system, also while the server is idle. Waiting 200 ms lets
    /// the next query reuse them: returning them at once cost a fifth of the
    /// reads under load, and waiting seconds doubled the peak.
    /// `_RJEM_MALLOC_CONF` in the environment wins over it.
    #[used]
    #[export_name = "_rjem_malloc_conf"]
    pub static CONF: Conf =
        Conf(c"background_thread:true,narenas:2,dirty_decay_ms:200,muzzy_decay_ms:0".as_ptr());

    /// The arenas of a server. Absent in the other commands.
    struct Arenas {
        kept: u32,
        passing: Vec<u32>,
    }
    static ARENAS: OnceLock<Option<Arenas>> = OnceLock::new();

    /// More would only spread what reads free over more places.
    const MAX_PASSING: usize = 16;

    fn create() -> Option<u32> {
        // SAFETY: the name is valid and the index is an `unsigned`.
        unsafe { raw::read::<u32>(b"arenas.create\0") }.ok()
    }

    pub fn separate_lifetimes() {
        ARENAS.get_or_init(|| {
            let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
            Some(Arenas {
                kept: create()?,
                passing: (0..cpus.min(MAX_PASSING))
                    .map(|_| create())
                    .collect::<Option<_>>()?,
            })
        });
    }

    pub fn allocate_for(lifetime: Lifetime) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        thread_local! {
            static CURRENT: Cell<Option<Lifetime>> = const { Cell::new(None) };
            static PASSING: Cell<Option<u32>> = const { Cell::new(None) };
        }
        let Some(Some(arenas)) = ARENAS.get() else {
            return;
        };
        if CURRENT.get() == Some(lifetime) {
            return;
        }
        let arena = match lifetime {
            Lifetime::Kept => arenas.kept,
            Lifetime::Passing => PASSING.get().unwrap_or_else(|| {
                let turn = NEXT.fetch_add(1, Ordering::Relaxed);
                let arena = arenas.passing[turn % arenas.passing.len()];
                PASSING.set(Some(arena));
                arena
            }),
        };
        // The thread's cache still holds blocks of the arena it leaves; given
        // out now, they would mix the two again.
        flush_thread_cache();
        // SAFETY: the name is valid and the index is an `unsigned`. On failure
        // the thread stays where it was, which is correct, only less tidy.
        if unsafe { raw::write::<u32>(b"thread.arena\0", arena) }.is_ok() {
            CURRENT.set(Some(lifetime));
        }
    }

    fn flush_thread_cache() {
        const NAME: &CStr = c"thread.tcache.flush";
        // SAFETY: this control takes no input and gives no output.
        unsafe {
            tikv_jemalloc_sys::mallctl(
                NAME.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            );
        }
    }

    pub fn heap_bytes() -> Option<(u64, u64)> {
        // The figures are a snapshot, taken again when the epoch advances.
        epoch::advance().ok()?;
        let in_use = stats::allocated::read().ok()? as u64;
        let resident = stats::resident::read().ok()? as u64;
        Some((in_use, resident.saturating_sub(in_use)))
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
mod imp {
    pub fn separate_lifetimes() {}
    pub fn allocate_for(_: super::Lifetime) {}
    pub fn heap_bytes() -> Option<(u64, u64)> {
        None
    }
}

/// How long most of what a thread is about to allocate will live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifetime {
    /// Past the request: the rows and index entries of a write.
    Kept,
    /// Until the response is sent.
    Passing,
}

/// Prepare separate arenas for [`allocate_for`], which does nothing before.
pub fn separate_lifetimes() {
    imp::separate_lifetimes();
}

/// From now on this thread allocates for `lifetime`. A wrong choice is only a
/// block in the less suitable arena: it is freed the same from any thread.
pub fn allocate_for(lifetime: Lifetime) {
    imp::allocate_for(lifetime);
}

/// `(in use, resident but free)` in bytes: what the process holds, and what the
/// allocator keeps to hand out again, its own bookkeeping included. `None`
/// where it cannot be asked.
pub fn heap_bytes() -> Option<(u64, u64)> {
    imp::heap_bytes()
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    use super::*;
    use tikv_jemalloc_ctl::raw;

    // SAFETY, for every `raw` call: the names are valid and the types are
    // the ones jemalloc documents for them.

    #[test]
    fn the_configuration_is_the_one_written_here() {
        unsafe {
            assert!(raw::read::<bool>(b"opt.background_thread\0").unwrap());
            assert_eq!(raw::read::<u32>(b"opt.narenas\0").unwrap(), 2);
            assert_eq!(raw::read::<isize>(b"opt.dirty_decay_ms\0").unwrap(), 200);
            assert_eq!(raw::read::<isize>(b"opt.muzzy_decay_ms\0").unwrap(), 0);
        }
    }

    #[test]
    fn what_is_allocated_is_counted_in_use() {
        let before = heap_bytes().unwrap().0;
        let block = std::hint::black_box(vec![1u8; 256 << 20]);
        let during = heap_bytes().unwrap().0;
        assert!(during >= before + (200 << 20), "{before} -> {during}");
        drop(block);
        assert!(heap_bytes().unwrap().0 < during - (200 << 20));
    }

    #[test]
    fn a_thread_moves_between_the_arenas_of_its_lifetimes() {
        separate_lifetimes();
        let arena = || unsafe { raw::read::<u32>(b"thread.arena\0").unwrap() };
        let visit = move || {
            allocate_for(Lifetime::Passing);
            let passing = arena();
            allocate_for(Lifetime::Kept);
            let kept = arena();
            allocate_for(Lifetime::Passing);
            assert_eq!(arena(), passing);
            assert_ne!(kept, passing);
            kept
        };
        let kept = visit();
        assert_eq!(std::thread::spawn(visit).join().unwrap(), kept);
    }
}
