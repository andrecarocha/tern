//! gpui 0.2.2 gives its app delegate no `applicationShouldTerminate:`, so a
//! quit that AppKit starts itself (the Dock menu, logging out, restarting, a
//! quit Apple Event) skips the unsaved-changes prompt. `install` adds that
//! method to gpui's delegate class. Delete this module once gpui has the hook.

use std::cell::{Cell, OnceCell};

use futures::channel::mpsc;
use gpui::App;
use objc2::ffi::class_addMethod;
use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2::{class, msg_send, sel};

/// `NSApplicationTerminateReply` values.
const TERMINATE_NOW: usize = 1;
const TERMINATE_LATER: usize = 2;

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
    static REQUESTS: OnceCell<mpsc::UnboundedSender<()>> = const { OnceCell::new() };
}

/// Adds `applicationShouldTerminate:` to gpui's app delegate. Each quit that
/// AppKit starts arrives on the returned channel, and AppKit waits until
/// `quit` or `cancel` settles it. Call once, on the main thread.
pub fn install() -> mpsc::UnboundedReceiver<()> {
    let (tx, rx) = mpsc::unbounded();
    REQUESTS.with(|requests| requests.set(tx)).ok();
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
    TERMINATION.set(Termination::Waiting);
    REQUESTS.with(|requests| requests.get().map(|tx| tx.unbounded_send(())));
    TERMINATE_LATER
}

#[cfg(test)]
mod tests {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};

    use super::install;

    const NS_TERMINATE_LATER: usize = 2;

    fn ask_appkit_to_terminate(delegate: *mut AnyObject) -> usize {
        unsafe {
            msg_send![delegate, applicationShouldTerminate: std::ptr::null_mut::<AnyObject>()]
        }
    }

    #[test]
    fn appkit_quit_waits_for_the_unsaved_changes_prompt() {
        let mut requests = install();
        let delegate: *mut AnyObject = unsafe { msg_send![class!(GPUIApplicationDelegate), new] };

        assert_eq!(ask_appkit_to_terminate(delegate), NS_TERMINATE_LATER);
        assert_eq!(requests.try_recv().ok(), Some(()), "Tern was asked to quit");
        assert_eq!(
            ask_appkit_to_terminate(delegate),
            NS_TERMINATE_LATER,
            "still waiting while the prompt is up"
        );
    }
}
