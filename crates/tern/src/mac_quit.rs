//! gpui 0.2.2 gives its app delegate no `applicationShouldTerminate:`, so a
//! quit that AppKit starts itself (the Dock menu, logging out, restarting, a
//! quit Apple Event) skips the unsaved-changes prompt. `install` adds that
//! method to gpui's delegate class. Delete this module once gpui has the hook.

use std::cell::{Cell, RefCell};

use futures::channel::mpsc;
use gpui::App;
use objc2::ffi::class_addMethod;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{class, msg_send, sel};

/// `NSApplicationTerminateReply` values.
pub const TERMINATE_NOW: usize = 1;
pub const TERMINATE_LATER: usize = 2;

/// Where a quit stands, as `applicationShouldTerminate:` sees it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Termination {
    /// Unsaved changes may be lost: ask about them first.
    Ask,
    /// AppKit got `NSTerminateLater` and waits for a reply.
    Waiting,
    /// Unsaved changes are settled: let the quit through.
    Allowed,
}

thread_local! {
    static TERMINATION: Cell<Termination> = const { Cell::new(Termination::Ask) };
    static REQUESTS: RefCell<Option<mpsc::UnboundedSender<()>>> = const { RefCell::new(None) };
}

/// Adds `applicationShouldTerminate:` to gpui's app delegate. Call once per
/// process, on the main thread.
pub fn install() {
    let added = AnyClass::get(c"GPUIApplicationDelegate").is_some_and(|delegate| unsafe {
        class_addMethod(
            std::ptr::from_ref(delegate).cast_mut(),
            sel!(applicationShouldTerminate:),
            std::mem::transmute::<ShouldTerminate, Imp>(should_terminate),
            c"Q@:@".as_ptr(),
        )
        .as_bool()
    });
    if !added {
        eprintln!(
            "tern: couldn't add applicationShouldTerminate: to gpui's app delegate, \
             so Dock Quit and logout won't ask about unsaved changes"
        );
    }
}

/// Each quit that AppKit starts from now on arrives here, and AppKit waits
/// until `quit` or `cancel` settles it. Replaces the previous receiver.
pub fn requests() -> mpsc::UnboundedReceiver<()> {
    let (tx, rx) = mpsc::unbounded();
    REQUESTS.set(Some(tx));
    rx
}

/// Quits once unsaved changes are settled. Use it in place of `cx.quit()`.
pub fn quit(cx: &mut App) {
    if TERMINATION.replace(Termination::Allowed) == Termination::Waiting {
        // Replying terminates at once, which tears down the `App` this update borrows.
        cx.spawn(async |_| reply(true)).detach();
    } else {
        cx.quit();
    }
}

/// Keeps running after the user cancelled a quit, and tells AppKit so if it asked.
pub fn cancel() {
    if TERMINATION.replace(Termination::Ask) == Termination::Waiting {
        reply(false);
    }
}

#[cfg(not(test))]
fn reply(terminate: bool) {
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let () = msg_send![app, replyToApplicationShouldTerminate: terminate];
    }
}

type ShouldTerminate = extern "C-unwind" fn(&AnyObject, Sel, *mut AnyObject) -> usize;

extern "C-unwind" fn should_terminate(_: &AnyObject, _: Sel, _: *mut AnyObject) -> usize {
    if TERMINATION.get() == Termination::Allowed {
        return TERMINATE_NOW;
    }
    // With nobody to ask, waiting would hang the quit, so it goes ahead. The
    // quit flush still snapshots unsaved text.
    let asked = REQUESTS.with_borrow(|requests| {
        requests
            .as_ref()
            .is_some_and(|tx| tx.unbounded_send(()).is_ok())
    });
    if !asked {
        return TERMINATE_NOW;
    }
    TERMINATION.set(Termination::Waiting);
    TERMINATE_LATER
}

#[cfg(test)]
type OnReply = Box<dyn FnMut(bool)>;

#[cfg(test)]
thread_local! {
    static REPLIES: RefCell<Option<OnReply>> = const { RefCell::new(None) };
}

/// In tests, replies to AppKit go to `on_reply` instead of ending the process.
#[cfg(test)]
fn reply(terminate: bool) {
    REPLIES.with_borrow_mut(|on_reply| on_reply.as_mut().map(|f| f(terminate)));
}

#[cfg(test)]
pub fn on_reply(f: impl FnMut(bool) + 'static) {
    REPLIES.set(Some(Box::new(f)));
}

/// Asks gpui's real app delegate whether to terminate, as AppKit does for the
/// Dock's Quit or a logout, and returns its `NSApplicationTerminateReply`.
#[cfg(test)]
pub fn appkit_asks_to_terminate() -> usize {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(install);
    unsafe {
        let delegate: *mut AnyObject = msg_send![class!(GPUIApplicationDelegate), new];
        msg_send![delegate, applicationShouldTerminate: std::ptr::null_mut::<AnyObject>()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appkit_quit_waits_for_the_unsaved_changes_prompt() {
        let mut requests = requests();

        assert_eq!(appkit_asks_to_terminate(), TERMINATE_LATER);
        assert_eq!(requests.try_recv().ok(), Some(()), "Tern was asked to quit");
        assert_eq!(
            appkit_asks_to_terminate(),
            TERMINATE_LATER,
            "still waiting while the prompt is up"
        );
    }

    #[test]
    fn appkit_quit_goes_ahead_when_nothing_listens() {
        drop(requests());
        assert_eq!(appkit_asks_to_terminate(), TERMINATE_NOW);
    }
}
