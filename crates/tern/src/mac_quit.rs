//! gpui 0.2.2 gives its app delegate no `applicationShouldTerminate:`, so a
//! quit that AppKit starts itself (the Dock menu, logging out, restarting, a
//! quit Apple Event) skips the unsaved-changes prompt. `install` adds that
//! method to gpui's delegate class. Delete this module once gpui has the hook.

use futures::channel::mpsc;

/// Adds `applicationShouldTerminate:` to gpui's app delegate. Each quit that
/// AppKit starts arrives on the returned channel.
pub fn install() -> mpsc::UnboundedReceiver<()> {
    mpsc::unbounded().1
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
