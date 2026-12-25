//! What the server asks of the C allocator, and what it reports about it.
//!
//! glibc gives threads their own arenas, up to eight per core, and an arena
//! keeps most of what was freed in it. With a thread per connection each arena
//! ends up holding the largest response any of its threads ever built: memory
//! the engine freed long ago, still resident. Other allocators are left alone.

/// Arenas on a single-CPU machine, unless the operator chose another number.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const ARENAS: libc::c_int = 2;

/// Cap the allocator's arenas where only one CPU runs the threads. Call it
/// before starting any thread. An explicit `MALLOC_ARENA_MAX`, or the same
/// setting in `GLIBC_TUNABLES`, wins.
///
/// With more CPUs threads really allocate at the same time, and the cap costs
/// more than it saves: with 16 clients on 8 CPUs, two arenas cut 100-row
/// queries from 694 to 48 per second, and two per CPU still lost 7 %.
pub fn limit_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let chosen = std::env::var_os("MALLOC_ARENA_MAX").is_some()
            || std::env::var("GLIBC_TUNABLES")
                .is_ok_and(|tunables| tunables.contains("glibc.malloc.arena_max"));
        let one_cpu = std::thread::available_parallelism().is_ok_and(|cpus| cpus.get() == 1);
        if one_cpu && !chosen {
            // SAFETY: only sets a limit inside malloc. A refusal (0) leaves
            // the default, which is correct, only larger.
            unsafe { libc::mallopt(libc::M_ARENA_MAX, ARENAS) };
        }
    }
}

/// `(in use, free but kept by the allocator)` in bytes. `None` where it cannot
/// be asked: not glibc, or older than 2.33. The second figure may include pages
/// already returned to the system, so it is an upper bound of what is resident.
pub fn heap_bytes() -> Option<(u64, u64)> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // Looked up at run time: the published binaries link against glibc 2.28.
        // SAFETY: the name is a valid C string, and the symbol, when present,
        // is glibc's `struct mallinfo2 mallinfo2(void)`.
        unsafe {
            let symbol = libc::dlsym(libc::RTLD_DEFAULT, c"mallinfo2".as_ptr());
            if symbol.is_null() {
                return None;
            }
            let mallinfo2: extern "C" fn() -> MallInfo2 = std::mem::transmute(symbol);
            let info = mallinfo2();
            Some((
                info.uordblks.saturating_add(info.hblkhd) as u64,
                info.fordblks as u64,
            ))
        }
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    None
}

/// glibc's `struct mallinfo2`, declared here because it is newer than the
/// glibc the binaries are built against.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[repr(C)]
#[allow(dead_code)]
struct MallInfo2 {
    arena: usize,
    ordblks: usize,
    smblks: usize,
    hblks: usize,
    hblkhd: usize,
    usmblks: usize,
    fsmblks: usize,
    uordblks: usize,
    fordblks: usize,
    keepcost: usize,
}
