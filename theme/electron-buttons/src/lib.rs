// SPDX-FileCopyrightText: 2026 buntOS contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! GTK 3 module `libbuntos-electron-buttons.so`: colored window buttons in Electron apps that draw them over their
//! page (`titleBarOverlay`), such as T3 Code.
//!
//! Since version 44, Electron takes the symbols of these buttons from the icon theme, through GTK 3
//! (`window-close-symbolic` and three more, <https://github.com/electron/electron/pull/52461>). This module sets the icon
//! theme `buntOS-buttons` (tools/window-buttons/generate.py) in the process of such an app. Other GTK 3 programs keep
//! their icons, because they use the same names in other places, for example to close a tab. GTK 4 loads no modules.
//!
//! The session script (greeter/data/root/usr/libexec/buntos/session) names it in `GTK_MODULES`. It does not link to GTK
//! and looks up the two functions in the process, so buntos-desktop does not depend on GTK 3. It must never stop an app:
//! if something is missing, it does nothing.

use std::{
    env,
    ffi::{CStr, c_char, c_int, c_void},
    mem,
    path::Path,
    ptr,
};

const ICON_THEME: &CStr = c"buntOS-buttons";

/// Electron has the code of the app in `resources/` next to its program.
fn is_electron(program: &Path) -> bool {
    program.parent().is_some_and(|dir| {
        ["app.asar", "app", "default_app.asar"]
            .iter()
            .any(|name| dir.join("resources").join(name).exists())
    })
}

/// Looks a function up in the program and the libraries it has loaded.
fn symbol(name: &CStr) -> Option<ptr::NonNull<c_void>> {
    // SAFETY: the name ends with a zero byte.
    ptr::NonNull::new(unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) })
}

/// GTK 3 calls this one time, at the end of `gtk_init`.
#[unsafe(no_mangle)]
pub extern "C" fn gtk_module_init(_argc: *mut c_int, _argv: *mut *mut *mut c_char) {
    if !env::current_exe().is_ok_and(|program| is_electron(&program)) {
        return;
    }
    let (Some(get_default), Some(set)) =
        (symbol(c"gtk_settings_get_default"), symbol(c"g_object_set"))
    else {
        return;
    };
    // SAFETY: the types are those of GTK 3 and GObject. The list of properties ends with a null pointer, and GObject
    // copies the string. A value that the program sets goes before the one of the desktop.
    unsafe {
        let get_default: extern "C" fn() -> *mut c_void = mem::transmute(get_default);
        let set: unsafe extern "C" fn(*mut c_void, *const c_char, ...) = mem::transmute(set);
        let settings = get_default();
        if !settings.is_null() {
            set(
                settings,
                c"gtk-icon-theme-name".as_ptr(),
                ICON_THEME.as_ptr(),
                ptr::null::<c_char>(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn finds_electron_by_its_resources() {
        let root = env::temp_dir().join(format!("buntos-electron-buttons-{}", std::process::id()));
        let program = root.join("app");
        let resources = root.join("resources");
        fs::create_dir_all(&resources).unwrap();
        assert!(!is_electron(&program));
        for name in ["app.asar", "app", "default_app.asar"] {
            fs::write(resources.join(name), "").unwrap();
            assert!(is_electron(&program), "{name}");
            fs::remove_file(resources.join(name)).unwrap();
        }
        // The usual place of a program: nothing next to it
        assert!(!is_electron(Path::new("/usr/bin/firefox-esr")));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn does_nothing_without_gtk() {
        gtk_module_init(ptr::null_mut(), ptr::null_mut());
        assert!(symbol(c"gtk_settings_get_default").is_none());
    }
}
