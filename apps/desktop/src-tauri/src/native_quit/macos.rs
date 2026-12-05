//! The pinned Tao delegate implements applicationWillTerminate (too late)
//! but not AppKit's cancellable applicationShouldTerminate. Add only that
//! public, optional delegate method to the actual instance's existing class.
//! The original delegate and every other selector are left intact.
use std::cell::RefCell;

use objc2::runtime::{AnyObject, Imp, Sel};
use objc2::{MainThreadMarker, ffi, sel};
use objc2_app_kit::{NSApplication, NSApplicationTerminateReply};

thread_local! {
    static REQUEST: RefCell<Option<Box<dyn Fn()>>> = RefCell::new(None);
}

extern "C-unwind" fn should_terminate(
    _delegate: &AnyObject,
    _selector: Sel,
    _app: &NSApplication,
) -> NSApplicationTerminateReply {
    // Never unwind into AppKit or approve an exit inside its callback.
    // The coordinator issues a separate Tauri exit only after all windows
    // prove their draft guards and seals.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        REQUEST.with(|request| {
            if let Some(request) = request.borrow().as_ref() {
                request();
            }
        });
    }));
    if result.is_err() {
        eprintln!("guarded native Quit callback failed");
    }
    NSApplicationTerminateReply::TerminateCancel
}

pub(super) fn install(request: impl Fn() + 'static) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("Quit ingress must install on the main thread")?;
    let app = NSApplication::sharedApplication(mtm);
    let delegate = app.delegate().ok_or("Tao AppKit delegate is missing")?;
    // SAFETY: A retained ProtocolObject is the real live Objective-C object;
    // object_getClass only reads its dynamic class.
    let class = unsafe {
        ffi::object_getClass(objc2::rc::Retained::as_ptr(&delegate).cast::<AnyObject>()).as_ref()
    }
    .ok_or("Tao AppKit delegate class is missing")?;
    let selector = sel!(applicationShouldTerminate:);
    let original = class
        .instance_method(sel!(applicationWillTerminate:))
        .map(|method| method.implementation());
    if class.name() != c"TaoAppDelegateParent"
        || original.is_none()
        || class.instance_method(selector).is_some()
    {
        return Err("Unsupported Tao AppKit delegate; cannot prove guarded Quit ingress".into());
    }
    // NSObject self/SEL/NSApplication argument and NSUInteger result;
    // NSApplicationTerminateReply is repr(transparent) over NSUInteger on
    // supported 64-bit macOS. Add, never replace a selector.
    // SAFETY: Exact verified class and absent selector, callback is permanent
    // for the process and follows the public NSApplicationDelegate ABI.
    let imp: Imp = unsafe {
        std::mem::transmute(
            should_terminate
                as extern "C-unwind" fn(
                    &AnyObject,
                    Sel,
                    &NSApplication,
                ) -> NSApplicationTerminateReply,
        )
    };
    if !unsafe {
        ffi::class_addMethod(
            (class as *const objc2::runtime::AnyClass).cast_mut(),
            selector,
            imp,
            c"Q@:@".as_ptr(),
        )
    }
    .as_bool()
    {
        return Err("Could not add cancellable AppKit Quit ingress".into());
    }
    if class
        .instance_method(selector)
        .is_none_or(|method| !std::ptr::fn_addr_eq(method.implementation(), imp))
    {
        return Err("Cancellable AppKit Quit ingress verification failed".into());
    }
    if class
        .instance_method(sel!(applicationWillTerminate:))
        .is_none_or(|method| !std::ptr::fn_addr_eq(method.implementation(), original.unwrap()))
    {
        return Err("Existing Tao termination callback changed".into());
    }
    REQUEST.with(|callback| *callback.borrow_mut() = Some(Box::new(request)));
    // AppKit can cache optional delegate selectors on assignment. Assign
    // the same retained delegate again, not a proxy/foreign delegate.
    app.setDelegate(Some(&delegate));
    if app
        .delegate()
        .is_none_or(|current| !std::ptr::eq(&*current, &*delegate))
    {
        return Err("Tao AppKit delegate changed while installing guarded Quit".into());
    }
    Ok(())
}
