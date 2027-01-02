//! File > Start Device, in a device's menu bar and the list's: zeroemu.app's devices, each
//! of which starts in a zeroemu of its own, or comes forward if it runs already, which its
//! checkmark says. Filled as it opens, as devices come and go in other zeroemus.

use super::*;
use crate::gpu::form;

type Id = *mut c_void;

/// The object that fills the menu and that its items go to, made once (UI thread). Never
/// let go: AppKit holds it weakly.
fn object() -> Id {
    static OBJECT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    let have = OBJECT.load(Ordering::Acquire);
    if !have.is_null() {
        return have;
    }
    unsafe {
        let name = CString::new("ZeroemuStartMenu").unwrap();
        let class = objc_allocateClassPair(cls("NSObject"), name.as_ptr(), 0);
        if class.is_null() {
            return std::ptr::null_mut();
        }
        let methods: [(&str, *const c_void, &str); 3] = [
            ("menuNeedsUpdate:", fill as *const c_void, "v24@0:8@16"),
            ("menuHasKeyEquivalent:forEvent:target:action:", has_key as *const c_void, "B48@0:8@16@24^@32^:40"),
            ("startDevice:", chosen as *const c_void, "v24@0:8@16"),
        ];
        for (selector, imp, types) in methods {
            let types = CString::new(types).unwrap();
            class_addMethod(class, sel(selector), imp, types.as_ptr());
        }
        objc_registerClassPair(class);
        let obj = msg0(msg0(class, sel("alloc")), sel("init"));
        OBJECT.store(obj, Ordering::Release);
        obj
    }
}

/// The File menu's Start Device item and its submenu (UI thread).
pub(super) unsafe fn item() -> Id {
    unsafe {
        let top = menu_item("Start Device", "", "", 0, 0, std::ptr::null_mut());
        // No action of its own: it only opens the submenu.
        msg_id(top, sel("setAction:"), std::ptr::null_mut());
        let menu = msg_id_ret(msg0(cls("NSMenu"), sel("alloc")), sel("initWithTitle:"), ns_str("Start Device"));
        msg_bool(menu, sel("setAutoenablesItems:"), 0);
        msg_id(menu, sel("setDelegate:"), object());
        msg_id(top, sel("setSubmenu:"), menu);
        msg_void(menu, sel("release"));
        top
    }
}

/// As the menu opens: the devices there are now.
extern "C" fn fill(_this: Id, _cmd: Id, menu: Id) {
    unsafe {
        msg_void(menu, sel("removeAllItems"));
        let add = |title: &str, enabled: bool| {
            let item = menu_item(title, "startDevice:", "", 0, 0, object());
            msg_bool(item, sel("setEnabled:"), enabled as i8);
            // The menu keeps it.
            msg_id(menu, sel("addItem:"), item);
            msg_void(item, sel("release"));
            item
        };
        let devices = form::start_items();
        if devices.is_empty() {
            add("No Devices", false);
        }
        for d in devices {
            let item = add(&d.name, d.can);
            msg_id(item, sel("setRepresentedObject:"), ns_str(&d.id));
            msg_i64(item, sel("setState:"), d.running as i64);
        }
        // In the list's own menu: what start_items found to have failed, its row shows too.
        list::refresh(None);
    }
}

/// None of its items has a shortcut: without this AppKit would fill the menu to look for
/// one each time a key is pressed with Command.
extern "C" fn has_key(_this: Id, _cmd: Id, _menu: Id, _event: Id, _target: *mut Id, _action: *mut Id) -> bool {
    false
}

extern "C" fn chosen(_this: Id, _cmd: Id, sender: Id) {
    let (id, name) = unsafe { (rust_str(msg0(sender, sel("representedObject"))), rust_str(msg0(sender, sel("title")))) };
    match form::start_or_show(&id, activate_pid) {
        // The list's own menu: its row says that it starts.
        Ok(()) => list::refresh(None),
        Err(e) => {
            eprintln!("zeroemu: {name} didn't start: {e}");
            crate::gpu::alert_failure(&format!("{name} didn't start"), &e, None);
        }
    }
}
