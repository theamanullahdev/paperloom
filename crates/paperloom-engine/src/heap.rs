//! Keeps the engine's heap tight (Linux with glibc; elsewhere these do nothing).
//!
//! glibc gives every busy thread its own memory arena and keeps freed pages
//! in them. A player with a dozen threads ends up holding tens of megabytes
//! it is not using. Two arenas are plenty here, and handing freed pages back
//! once a file has been opened (which is when most of it is left over) costs
//! a few microseconds. Playback is not touched.

/// At start-up, before the player makes its threads.
pub fn limit_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt only sets an allocator parameter.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

/// Gives unused heap pages back.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
pub fn trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only returns free pages to the system.
    unsafe {
        libc::malloc_trim(0);
    }
}
