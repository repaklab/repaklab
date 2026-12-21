//! macOS only: Quit (Cmd+Q, the app menu's "Quit Repak Lab", the Dock's Quit, logout) goes
//! through the window's close path instead of ending the process (docs/design/gui.md §5.3).
//!
//! Every one of those ends in `-[NSApplication terminate:]` (Slint's default app menu is muda's
//! `PredefinedMenuItem::quit`, selector `terminate:`). winit's application delegate does not
//! answer `applicationShouldTerminate:`, so AppKit terminates at once: no CloseRequested, no
//! unsaved-edits prompt, no clean stop of a running scan. We add that one method to the delegate's
//! class: it answers NSTerminateCancel and sends the window a CloseRequested on the next event-loop
//! turn, exactly what the close button does. When that path hides the window, Slint's event loop
//! ends and `main` returns as after the close button.

use std::cell::RefCell;
use std::time::Duration;

use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{class, ffi, msg_send, sel};

thread_local! {
    /// What a Quit does: set once by `route_quit`, called on the main (event-loop) thread.
    static ON_QUIT: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

/// `NSApplicationTerminateReply::NSTerminateCancel`.
const NS_TERMINATE_CANCEL: usize = 0;

/// `-applicationShouldTerminate:(NSApplication *)sender` -> `NSApplicationTerminateReply`.
extern "C-unwind" fn should_terminate(_this: *mut AnyObject, _cmd: Sel, _sender: *mut AnyObject) -> usize {
    // Deferred: AppKit is in the middle of a menu action or Apple event here.
    slint::Timer::single_shot(Duration::ZERO, || {
        ON_QUIT.with(|q| {
            if let Some(f) = q.borrow().as_ref() {
                f();
            }
        });
    });
    NS_TERMINATE_CANCEL
}

/// Routes every Quit to `on_quit`. Call on the main thread after the first Slint window exists
/// (winit installs its application delegate when Slint's backend creates the event loop).
pub fn route_quit(on_quit: impl Fn() + 'static) -> Result<(), &'static str> {
    ON_QUIT.with(|q| *q.borrow_mut() = Some(Box::new(on_quit)));
    // SAFETY: main thread (Slint's event-loop thread); plain AppKit messages with their documented
    // types; the added method's C signature matches its type encoding "Q@:@" (NSUInteger return,
    // self, _cmd, sender) on both 64-bit macOS targets.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if app.is_null() {
            return Err("no NSApplication");
        }
        let delegate: *mut AnyObject = msg_send![app, delegate];
        if delegate.is_null() {
            return Err("no application delegate");
        }
        let cls: *mut AnyClass = ((*delegate).class() as *const AnyClass).cast_mut();
        let imp = std::mem::transmute::<extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> usize, Imp>(
            should_terminate,
        );
        if !ffi::class_addMethod(cls, sel!(applicationShouldTerminate:), imp, c"Q@:@".as_ptr()).as_bool() {
            return Err("the application delegate already answers applicationShouldTerminate:");
        }
        // Set the same delegate again, in case AppKit caches which methods it answers.
        let _: () = msg_send![app, setDelegate: std::ptr::null_mut::<AnyObject>()];
        let _: () = msg_send![app, setDelegate: delegate];
    }
    Ok(())
}
