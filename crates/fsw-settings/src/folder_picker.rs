//! Native folder picker (`IFileOpenDialog` + `FOS_PICKFOLDERS`) — the modern
//! "open a file in Word"-style dialog, restricted to filesystem folders.
//!
//! `windows-sys` ships the GUIDs and the raw COM allocator but no interface
//! vtables, so the two vtables we touch are hand-declared. The slot order is
//! the SDK's own `ShObjIdl_core.h` declaration order (`IFileDialog` methods
//! verified slot-by-slot against it); unused slots are typed `*mut c_void`
//! and never called. The dialog runs on a dedicated STA thread so its nested
//! modal message loop can never re-enter `windows-reactor`'s `Component::update`
//! borrow on the UI thread.

use windows_sys::core::{GUID, PCWSTR, PWSTR};

const CLSID_FILE_OPEN_DIALOG: GUID = GUID {
    data1: 0xdc1c_5a9c,
    data2: 0xe88a,
    data3: 0x4dde,
    data4: [0xa5, 0xa1, 0x60, 0xf8, 0x2a, 0x20, 0xae, 0xf7],
};
const IID_IFILE_OPEN_DIALOG: GUID = GUID {
    data1: 0xd57c_7288,
    data2: 0xd4ad,
    data3: 0x4768,
    data4: [0xbe, 0x02, 0x9d, 0x96, 0x95, 0x32, 0xd9, 0x60],
};
const FOS_PICKFOLDERS: u32 = 0x20;
const FOS_FORCEFILESYSTEM: u32 = 0x40;
const SIGDN_FILESYSPATH: u32 = 0x8005_8000;
const S_OK: i32 = 0;

#[allow(non_snake_case)]
#[repr(C)]
struct IFileDialogVtbl {
    QueryInterface: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const GUID,
        *mut *mut core::ffi::c_void,
    ) -> i32,
    AddRef: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    Release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    Show: unsafe extern "system" fn(*mut core::ffi::c_void, Hwnd) -> i32,
    SetFileTypes: *mut core::ffi::c_void,
    SetFileTypeIndex: *mut core::ffi::c_void,
    GetFileTypeIndex: *mut core::ffi::c_void,
    Advise: *mut core::ffi::c_void,
    Unadvise: *mut core::ffi::c_void,
    SetOptions: unsafe extern "system" fn(*mut core::ffi::c_void, u32) -> i32,
    GetOptions: unsafe extern "system" fn(*mut core::ffi::c_void, *mut u32) -> i32,
    SetDefaultFolder: *mut core::ffi::c_void,
    SetFolder: *mut core::ffi::c_void,
    GetFolder: *mut core::ffi::c_void,
    GetCurrentSelection: *mut core::ffi::c_void,
    SetFileName: *mut core::ffi::c_void,
    GetFileName: *mut core::ffi::c_void,
    SetTitle: unsafe extern "system" fn(*mut core::ffi::c_void, PCWSTR) -> i32,
    SetOkButtonLabel: *mut core::ffi::c_void,
    SetFileNameLabel: *mut core::ffi::c_void,
    GetResult:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut *mut core::ffi::c_void) -> i32,
    AddPlace: *mut core::ffi::c_void,
    SetDefaultExtension: *mut core::ffi::c_void,
    Close: *mut core::ffi::c_void,
    SetClientGuid: *mut core::ffi::c_void,
    ClearClientData: *mut core::ffi::c_void,
    SetFilter: *mut core::ffi::c_void,
}

#[allow(non_snake_case)]
#[repr(C)]
struct IShellItemVtbl {
    QueryInterface: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const GUID,
        *mut *mut core::ffi::c_void,
    ) -> i32,
    AddRef: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    Release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    BindToHandler: *mut core::ffi::c_void,
    GetParent: *mut core::ffi::c_void,
    GetDisplayName: unsafe extern "system" fn(*mut core::ffi::c_void, u32, *mut PWSTR) -> i32,
    GetAttributes: *mut core::ffi::c_void,
    Compare: *mut core::ffi::c_void,
}

type Hwnd = *mut core::ffi::c_void;

/// Discovers this process's own top-level window by title.
///
/// Enumerates top-level windows of the **current process only** and matches the
/// title exactly: a bare `FindWindowW(NULL, title)` can return *another*
/// instance's window (a leftover dev build, or the second instance racing the
/// first), and a cross-process HWND is useless as a dialog owner. Returns 0
/// when the reactor has not materialized the window yet.
pub(crate) fn current_process_window() -> isize {
    #[cfg(windows)]
    unsafe {
        use std::sync::atomic::{AtomicIsize, Ordering};
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindow,
        };

        static CACHED_HWND: AtomicIsize = AtomicIsize::new(0);
        struct Match {
            process_id: u32,
            title: Vec<u16>,
            found: isize,
        }
        unsafe extern "system" fn on_window(
            window: windows_sys::Win32::Foundation::HWND,
            lparam: isize,
        ) -> i32 {
            unsafe {
                let state = &mut *(lparam as *mut Match);
                let mut owner = 0u32;
                GetWindowThreadProcessId(window, &raw mut owner);
                if owner != state.process_id {
                    return 1;
                }
                let expected_len = state.title.len().saturating_sub(1);
                let length = GetWindowTextLengthW(window);
                let Ok(length) = usize::try_from(length) else {
                    return 1;
                };
                if length != expected_len {
                    return 1;
                }
                let mut text = [0u16; 64];
                if length >= text.len() {
                    return 1;
                }
                let Ok(capacity) = i32::try_from(text.len()) else {
                    return 1;
                };
                let copied = GetWindowTextW(window, text.as_mut_ptr(), capacity);
                let Ok(copied) = usize::try_from(copied) else {
                    return 1;
                };
                // `title` is NUL-terminated; compare the text without it.
                if text.get(..copied) == state.title.get(..expected_len) {
                    state.found = window as isize;
                    return 0;
                }
                1
            }
        }

        let cached = CACHED_HWND.load(Ordering::Acquire);
        if cached != 0 && IsWindow(cached as windows_sys::Win32::Foundation::HWND) != 0 {
            return cached;
        }

        let mut state = Match {
            process_id: GetCurrentProcessId(),
            title: crate::to_wide(crate::WINDOW_TITLE),
            found: 0,
        };
        EnumWindows(Some(on_window), (&raw mut state) as isize);
        if state.found != 0 {
            CACHED_HWND.store(state.found, Ordering::Release);
        }
        state.found
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Opens the modal picker owned by this process's settings window on a
/// dedicated STA thread so the dialog's nested message loop never re-enters
/// `windows-reactor`'s UI-thread drain borrow. Returns the chosen filesystem
/// folder, or `None` on cancel or any COM failure — a broken picker must never
/// fabricate a root.
pub fn pick_folder_owned_by(parent_hwnd: isize) -> Option<String> {
    #[cfg(windows)]
    {
        std::thread::Builder::new()
            .name("fsw-folder-picker".to_owned())
            .spawn(move || pick_folder_sta(parent_hwnd))
            .ok()
            .and_then(|handle| handle.join().ok())
            .flatten()
    }
    #[cfg(not(windows))]
    {
        let _ = parent_hwnd;
        None
    }
}

#[cfg(windows)]
fn pick_folder_sta(parent_hwnd: isize) -> Option<String> {
    unsafe {
        use windows_sys::Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
            CoCreateInstance, CoInitializeEx, CoUninitialize,
        };

        if CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        ) < 0
        {
            return None;
        }
        let parent: Hwnd = parent_hwnd as Hwnd;
        let mut dialog: *mut core::ffi::c_void = std::ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_FILE_OPEN_DIALOG,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IFILE_OPEN_DIALOG,
            &raw mut dialog,
        );
        let result = if hr == S_OK && !dialog.is_null() {
            let result = run_dialog(dialog, parent);
            // The vtable lives behind the same pointer; Release is slot 2.
            let vtbl = (*dialog.cast::<*mut IFileDialogVtbl>()).cast::<IFileDialogVtbl>();
            ((*vtbl).Release)(dialog);
            result
        } else {
            None
        };
        CoUninitialize();
        result
    }
}

#[cfg(windows)]
unsafe fn run_dialog(dialog: *mut core::ffi::c_void, parent: Hwnd) -> Option<String> {
    use windows_sys::Win32::System::Com::CoTaskMemFree;

    let vtbl = unsafe { (*dialog.cast::<*mut IFileDialogVtbl>()).as_ref() }?;
    let mut options = 0u32;
    if unsafe { (vtbl.GetOptions)(dialog, &raw mut options) } != S_OK {
        return None;
    }
    if unsafe { (vtbl.SetOptions)(dialog, options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM) } != S_OK
    {
        return None;
    }
    let title = crate::to_wide("Choose the folder that / opens");
    if unsafe { (vtbl.SetTitle)(dialog, title.as_ptr()) } != S_OK {
        return None;
    }
    if unsafe { (vtbl.Show)(dialog, parent) } != S_OK {
        return None; // cancelled or failed
    }

    let mut item: *mut core::ffi::c_void = std::ptr::null_mut();
    if unsafe { (vtbl.GetResult)(dialog, &raw mut item) } != S_OK || item.is_null() {
        return None;
    }
    let path = unsafe { display_path(item) };
    unsafe {
        let item_vtbl = (*item.cast::<*mut IShellItemVtbl>()).cast::<IShellItemVtbl>();
        ((*item_vtbl).Release)(item);
        if !path.0.is_null() {
            CoTaskMemFree(path.0.cast());
        }
    }
    path.1
}

/// `(raw PWSTR, string)` so the caller can free after conversion.
#[cfg(windows)]
unsafe fn display_path(item: *mut core::ffi::c_void) -> (PWSTR, Option<String>) {
    let Some(vtbl) = (unsafe { (*item.cast::<*mut IShellItemVtbl>()).as_ref() }) else {
        return (std::ptr::null_mut(), None);
    };
    let mut wide: PWSTR = std::ptr::null_mut();
    if unsafe { (vtbl.GetDisplayName)(item, SIGDN_FILESYSPATH, &raw mut wide) } != S_OK
        || wide.is_null()
    {
        return (wide, None);
    }
    // Wide string → String, bounded by the NUL.
    let mut len = 0usize;
    unsafe {
        while *wide.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(wide, len);
        (wide, Some(String::from_utf16_lossy(slice)))
    }
}
