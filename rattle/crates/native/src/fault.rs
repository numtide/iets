//! A text and an exit code for a process that runs out of a stack or a region.

unsafe extern "C" {
    fn native_catch_faults(code: i32);
    fn native_signal_stack();
    fn native_guard(at: usize, bytes: usize, text: *const u8, size: usize) -> i32;
}

/// From now on, a stack overflow or an access to a guard prints a text and ends the process with `code`.
/// Any other bad access prints its address, and then ends by its signal.
pub fn catch(code: i32) {
    unsafe { native_catch_faults(code) }
}

/// Lets the handlers run when C code has filled this thread's stack. `catch` does it for its own thread.
pub fn use_signal_stack() {
    unsafe { native_signal_stack() }
}

/// Makes these pages a guard: an access ends the process with `text`. There is room for 8.
/// Call it before other threads start.
///
/// # Safety
/// They are the caller's region, and nobody needs what they hold.
pub unsafe fn guard(at: *const u8, bytes: usize, text: &'static str) -> std::io::Result<()> {
    unsafe { crate::vm::protect(at, bytes)? };
    assert!(unsafe { native_guard(at.addr(), bytes, text.as_ptr(), text.len()) } != 0, "too many guards");
    Ok(())
}
