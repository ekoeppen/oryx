//! File open requests on macOS (Finder double-click, Open With, Dock
//! drop, `open -a Oryx <file>`). winit 0.30's `WinitApplicationDelegate`
//! implements neither `application:openURLs:` nor any older open-file
//! delegate method, so AppKit falls back to `NSDocumentController` and
//! reports that Oryx cannot open the declared document format.
//!
//! This module adds `application:openURLs:` to winit's application
//! delegate class after `EventLoop` creation, refreshes `NSApplication`'s
//! delegate so AppKit updates its cached responder flags, collects local
//! file URLs into a shared queue, and wakes the event loop. Paths that
//! arrive before the window exists stay queued until `resumed` drains
//! them.

use std::ffi::c_char;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use objc2::ffi::class_addMethod;
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
use objc2::sel;
use objc2_app_kit::NSApplication;
use objc2_foundation::{MainThreadMarker, NSArray, NSURL};

use crate::doc::images::Waker;

/// Shared open-file queue and event-loop waker used by the Objective-C
/// delegate callback.
struct State {
    queue: Queue,
    wake: Waker,
}

#[derive(Default)]
struct Queue {
    paths: Mutex<Vec<PathBuf>>,
}

impl Queue {
    fn push_all(&self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let mut pending = self.paths.lock().unwrap_or_else(|e| e.into_inner());
        pending.extend(paths);
    }

    fn take(&self) -> Vec<PathBuf> {
        let mut pending = self.paths.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *pending)
    }
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

/// Installs `application:openURLs:` on winit's application delegate.
/// Must be called on the main thread after `EventLoop::with_user_event().build()`.
pub fn install(wake: Waker) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let state = STATE.get_or_init(|| {
        Mutex::new(State {
            queue: Queue::default(),
            wake: wake.clone(),
        })
    });
    state.lock().unwrap_or_else(|e| e.into_inner()).wake = wake;

    let app = NSApplication::sharedApplication(mtm);
    // SAFETY: `app.delegate()` returns the delegate winit installed on
    // `NSApplication::sharedApplication` during `EventLoop::build()`.
    let Some(delegate) = (unsafe { app.delegate() }) else {
        return;
    };
    let obj: &AnyObject = unsafe { &*(&*delegate as *const _ as *const AnyObject) };
    let cls = obj.class() as *const AnyClass as *mut _;
    let selector = sel!(application:openURLs:);
    // SAFETY: `open_urls` matches the Objective-C signature
    // `-(void)application:(NSApplication *)app openURLs:(NSArray<NSURL *> *)urls`
    // (`v@:@@`) and never unwinds across the FFI boundary.
    let imp: Imp = unsafe {
        std::mem::transmute::<
            extern "C" fn(&AnyObject, Sel, &NSApplication, &NSArray<NSURL>),
            Imp,
        >(open_urls)
    };
    const ENCODING: *const c_char = c"v@:@@".as_ptr();
    let added = unsafe { class_addMethod(cls, selector.as_ptr(), Some(imp), ENCODING) };
    // `BOOL` is `bool` on arm64 and `i8` on x86_64 macOS.
    if Bool::from_raw(added).as_bool() {
        // AppKit caches which delegate selectors are implemented when
        // `setDelegate:` runs; re-setting refreshes those flags before
        // `finishLaunching` dispatches any pending open-document event.
        app.setDelegate(None);
        app.setDelegate(Some(&*delegate));
    }
}

/// Takes any file paths delivered by macOS since the last call, in order.
pub fn take() -> Vec<PathBuf> {
    let Some(state) = STATE.get() else {
        return Vec::new();
    };
    state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .queue
        .take()
}

extern "C" fn open_urls(
    _this: &AnyObject,
    _cmd: Sel,
    _app: &NSApplication,
    urls: &NSArray<NSURL>,
) {
    let mut paths = Vec::new();
    for url in urls.iter() {
        // SAFETY: `isFileURL` and `path` are standard `NSURL` getters.
        if unsafe { url.isFileURL() } {
            if let Some(path) = unsafe { url.path() } {
                paths.push(PathBuf::from(path.to_string()));
            }
        }
    }
    if paths.is_empty() {
        return;
    }
    let Some(state) = STATE.get() else {
        return;
    };
    let wake = {
        let guard = state.lock().unwrap_or_else(|e| e.into_inner());
        guard.queue.push_all(paths);
        guard.wake.clone()
    };
    wake();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_preserves_order_and_empties_on_take() {
        let queue = Queue::default();
        queue.push_all(vec![PathBuf::from("/a.md"), PathBuf::from("/b.md")]);
        queue.push_all(vec![]);
        queue.push_all(vec![PathBuf::from("/c.rs")]);
        assert_eq!(
            queue.take(),
            vec![
                PathBuf::from("/a.md"),
                PathBuf::from("/b.md"),
                PathBuf::from("/c.rs"),
            ]
        );
        assert!(queue.take().is_empty());
    }
}
