//! Windows: ending the program without waiting for the graphics driver (docs/design/gui.md §5.1).
//!
//! AMD's OpenGL driver (and the Direct3D 12 it loads) keeps worker threads at the lowest thread
//! priority. An ordinary exit waits for them twice: in `wglDeleteContext` when the window is
//! dropped, and in the kernel, where every thread has to run once more to end. While other
//! programs use all processors these threads get no time, and the finished program stayed in the
//! process list for half a minute and more, without a window.

use std::ffi::c_void;

type Handle = *mut c_void;

/// `THREADENTRY32`.
#[repr(C)]
#[derive(Default)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    thread: u32,
    process: u32,
    base_priority: i32,
    delta_priority: i32,
    flags: u32,
}

const TH32CS_SNAPTHREAD: u32 = 4;
const THREAD_SET_INFORMATION: u32 = 0x20;
const THREAD_PRIORITY_NORMAL: i32 = 0;
/// The base priority of a normal thread in a normal process.
const NORMAL_BASE: i32 = 8;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> Handle;
    fn GetCurrentProcessId() -> u32;
    fn TerminateProcess(process: Handle, code: u32) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> Handle;
    fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
    fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
    fn OpenThread(access: u32, inherit: i32, thread: u32) -> Handle;
    fn SetThreadPriority(thread: Handle, priority: i32) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
}

/// Ends the process now, with exit code 0: nothing is dropped and no library is told. Only for
/// the end of `main`, when the scanner's worker thread has ended (its stop path has run) and
/// everything is saved.
pub fn end_process() -> ! {
    // SAFETY: plain kernel32 calls; the entry is a valid THREADENTRY32 with its size set, and
    // every handle opened here is closed. Raising the priority of a thread about to end and
    // terminating the own process break nothing that is used afterwards.
    unsafe {
        let me = GetCurrentProcessId();
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        // INVALID_HANDLE_VALUE: no list, so they end when they get their turn.
        if snapshot as isize != -1 {
            let mut e = ThreadEntry { size: size_of::<ThreadEntry>() as u32, ..ThreadEntry::default() };
            let mut more = Thread32First(snapshot, &mut e) != 0;
            while more {
                if e.process == me && e.base_priority < NORMAL_BASE {
                    let t = OpenThread(THREAD_SET_INFORMATION, 0, e.thread);
                    if !t.is_null() {
                        SetThreadPriority(t, THREAD_PRIORITY_NORMAL);
                        CloseHandle(t);
                    }
                }
                more = Thread32Next(snapshot, &mut e) != 0;
            }
            CloseHandle(snapshot);
        }
        TerminateProcess(GetCurrentProcess(), 0);
    }
    std::process::exit(0)
}
