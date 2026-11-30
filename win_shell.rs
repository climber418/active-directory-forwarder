//! Safe wrapper around the Win32/COM calls used to resolve the directory shown
//! by the active window. All `unsafe` interop lives in this module.

use log::{info, warn};
use std::path::PathBuf;

use windows::core::{Interface, PWSTR};
use windows::Win32::{
    Foundation::{BOOL, HWND, LPARAM},
    System::{
        Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, IDispatch, IServiceProvider,
            CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED,
        },
        Variant::VARIANT,
    },
    UI::Shell::{
        Folder2, IFolderView, IShellBrowser, IShellFolderViewDual, IShellItem, IShellView,
        IShellWindows, IWebBrowser2, ShellWindows, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_FILESYSPATH,
    },
    UI::WindowsAndMessaging::{
        EnumChildWindows, EnumWindows, GetAncestor, GetClassNameW, GetForegroundWindow,
        GetWindowTextW, IsIconic, IsWindowVisible, GA_ROOTOWNER,
    },
};

/// Windows 11 renders each Explorer tab as a child window of this class.
const TAB_CLASS: &str = "ShellTabWindowClass";

/// Directory shown by the active window.
///
/// Explorer windows resolve their current folder, the desktop and taskbar
/// resolve to the user's desktop, and any other application resolves to the
/// user's home directory. Returns `None` when nothing can be resolved.
pub fn active_directory() -> Option<PathBuf> {
    info!("active_directory:-->");

    // SAFETY: initializing COM for this short-lived process; it exits right
    // after launching the target, so there is no CoUninitialize.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() {
        warn!("No foreground window, cannot resolve active window directory");
        return None;
    }
    info!("Foreground window handle: {:?} ({})", fg, window_desc(fg));

    let path = match window_class(fg).as_str() {
        "CabinetWClass" | "ExploreWClass" => explorer_folder_path(fg),
        "Progman" | "WorkerW" | "Shell_TrayWnd" => {
            info!("Foreground window is the desktop or taskbar");
            dirs::desktop_dir()
        }
        _ => {
            info!("Foreground window is not Explorer, desktop or taskbar");
            dirs::home_dir()
        }
    };

    info!("active_directory:<-- {:?}", path);
    path
}

#[derive(Default)]
struct TabSearch {
    active: Option<HWND>,
    first: Option<HWND>,
}

unsafe extern "system" fn find_tab_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points at the `TabSearch` owned by `active_tab`; it stays
    // alive and exclusively borrowed until the synchronous enumeration returns.
    let search = unsafe { &mut *(lparam.0 as *mut TabSearch) };

    let mut class_name = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut class_name) };
    if len <= 0 || String::from_utf16_lossy(&class_name[..len as usize]) != TAB_CLASS {
        return true.into();
    }

    // A visible tab is the active one, so there is no need to keep enumerating.
    if unsafe { IsWindowVisible(hwnd) }.as_bool() {
        search.active = Some(hwnd);
        return false.into();
    }
    if search.first.is_none() {
        search.first = Some(hwnd);
    }
    true.into()
}

/// Active tab window under a frame window.
fn active_tab(frame: HWND) -> Option<HWND> {
    let mut search = TabSearch::default();
    // SAFETY: `search` outlives the synchronous enumeration and the callback
    // only touches the pointer handed to it.
    let _ = unsafe {
        EnumChildWindows(
            Some(frame),
            Some(find_tab_cb),
            LPARAM(&mut search as *mut _ as isize),
        )
    };
    search.active.or(search.first)
}

/// Frame window (Explorer's top-level window) owning a shell window item.
fn frame_of(dispatch: &IDispatch) -> Option<HWND> {
    let web_browser: IWebBrowser2 = dispatch.cast().ok()?;
    let hwnd = unsafe { web_browser.HWND() }.ok()?.0;
    if hwnd == 0 {
        None
    } else {
        Some(HWND(hwnd as *mut core::ffi::c_void))
    }
}

struct ShellWindow {
    dispatch: IDispatch,
    browser: IShellBrowser,
    frame: Option<HWND>,
    tab: HWND,
}

struct TopmostSearch<'a> {
    windows: &'a [ShellWindow],
    found: Option<usize>,
}

/// `EnumWindows` walks in Z order (most recently activated first); the first
/// visible candidate wins.
unsafe extern "system" fn topmost_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: same contract as `find_tab_cb`.
    let search = unsafe { &mut *(lparam.0 as *mut TopmostSearch) };
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
        return true.into();
    }
    let matched = search
        .windows
        .iter()
        .position(|w| w.frame.map_or(false, |f| f.0 == hwnd.0));
    if let Some(index) = matched {
        search.found = Some(index);
        return false.into();
    }
    true.into()
}

fn window_class(hwnd: HWND) -> String {
    let mut class_name = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut class_name) }.max(0) as usize;
    String::from_utf16_lossy(&class_name[..len])
}

fn window_desc(hwnd: HWND) -> String {
    let mut class_name = [0u16; 128];
    let class_len = unsafe { GetClassNameW(hwnd, &mut class_name) }.max(0) as usize;
    let mut title = [0u16; 256];
    let title_len = unsafe { GetWindowTextW(hwnd, &mut title) }.max(0) as usize;
    format!(
        "{} / {}",
        String::from_utf16_lossy(&class_name[..class_len]),
        String::from_utf16_lossy(&title[..title_len])
    )
}

fn collect_windows(shell_windows: &IShellWindows) -> Vec<ShellWindow> {
    let count = unsafe { shell_windows.Count() }.unwrap_or_default();
    info!("Total shell windows count: {}", count);

    let mut windows = Vec::new();
    for i in 0..count {
        let variant = VARIANT::from(i);
        let dispatch: IDispatch = match unsafe { shell_windows.Item(&variant) } {
            Ok(dispatch) => dispatch,
            Err(e) => {
                warn!("Failed to get shell window index {}: {:?}", i, e);
                continue;
            }
        };

        let browser = match to_browser(&dispatch) {
            Some(browser) => browser,
            None => {
                info!("Shell browser is None for index {}, skipping", i);
                continue;
            }
        };

        let tab = match unsafe { browser.GetWindow() } {
            Ok(hwnd) => hwnd,
            Err(e) => {
                warn!("GetWindow failed for index {}: {:?}", i, e);
                continue;
            }
        };
        let frame = frame_of(&dispatch);

        info!("Shell window {}: frame={:?}, tab={:?}", i, frame, tab);
        windows.push(ShellWindow {
            dispatch,
            browser,
            frame,
            tab,
        });
    }
    windows
}

/// Pick the active tab when several tabs share the same frame window.
fn pick_tab<'a>(windows: &'a [ShellWindow], frame: HWND) -> Option<&'a ShellWindow> {
    let on_frame = |w: &&ShellWindow| w.frame.map_or(false, |f| f.0 == frame.0);

    if let Some(tab) = active_tab(frame) {
        if let Some(target) = windows.iter().find(|w| on_frame(w) && w.tab.0 == tab.0) {
            return Some(target);
        }
    }
    windows.iter().find(on_frame)
}

/// Find the browser object belonging to the foreground window.
///
/// AHK compares `window.hwnd` (the frame window) against the foreground window,
/// while `IShellBrowser::GetWindow` returns the tab window, so both participate
/// in matching; when several tabs share a frame, the active tab wins.
/// If the foreground window is not Explorer (e.g. launched from a launcher or a
/// console), fall back to the topmost visible Explorer window, i.e. the most
/// recently used one.
fn find_browser(shell_windows: &IShellWindows, fg: HWND) -> Option<(IDispatch, IShellBrowser)> {
    let windows = collect_windows(shell_windows);
    if windows.is_empty() {
        warn!("No shell window candidate found");
        return None;
    }

    // 1. The foreground window is a shell window or one of its popup windows.
    let root_owner = unsafe { GetAncestor(fg, GA_ROOTOWNER) };
    for window in &windows {
        if let Some(frame) = window.frame {
            if frame.0 == fg.0 || frame.0 == root_owner.0 {
                let target = pick_tab(&windows, frame)?;
                return Some((target.dispatch.clone(), target.browser.clone()));
            }
        }
        if window.tab.0 == fg.0 {
            return Some((window.dispatch.clone(), window.browser.clone()));
        }
    }

    // 2. Otherwise take the most recently activated Explorer window.
    let mut search = TopmostSearch {
        windows: &windows,
        found: None,
    };
    // SAFETY: `search` outlives the synchronous enumeration.
    let _ = unsafe { EnumWindows(Some(topmost_cb), LPARAM(&mut search as *mut _ as isize)) };

    let index = match search.found {
        Some(index) => index,
        None => {
            warn!("All shell windows are hidden or minimized");
            return None;
        }
    };
    let window = &windows[index];
    let frame = window.frame?;
    info!(
        "Foreground window is not explorer, using most recently used frame: {:?}",
        frame
    );
    let target = pick_tab(&windows, frame).unwrap_or(window);
    Some((target.dispatch.clone(), target.browser.clone()))
}

/// Document object of a shell window, i.e. `window.document` in AHK.
fn document_view(dispatch: &IDispatch) -> Option<IShellFolderViewDual> {
    if let Ok(view) = dispatch.cast::<IShellFolderViewDual>() {
        return Some(view);
    }
    let web_browser: IWebBrowser2 = dispatch.cast().ok()?;
    let document = unsafe { web_browser.Document() }.ok()?;
    document.cast().ok()
}

/// Equivalent of AHK's `window.document.Folder.Self.Path`.
fn folder_path(dispatch: &IDispatch) -> String {
    let Some(view) = document_view(dispatch) else {
        warn!("IShellFolderViewDual is not available for this shell window");
        return String::new();
    };
    let folder = match unsafe { view.Folder() } {
        Ok(folder) => folder,
        Err(e) => {
            warn!("Failed to get folder from shell view: {:?}", e);
            return String::new();
        }
    };
    // `Self` is defined on Folder2.
    let item = match folder
        .cast::<Folder2>()
        .and_then(|folder2| unsafe { folder2.Self_() })
    {
        Ok(item) => item,
        Err(e) => {
            warn!("Failed to get folder self item: {:?}", e);
            return String::new();
        }
    };
    match unsafe { item.Path() } {
        Ok(path) => path.to_string(),
        Err(e) => {
            warn!("Failed to get folder path: {:?}", e);
            String::new()
        }
    }
}

fn to_browser(dispatch: &IDispatch) -> Option<IShellBrowser> {
    let service_provider: IServiceProvider = dispatch.cast().ok()?;
    unsafe { service_provider.QueryService::<IShellBrowser>(&IShellBrowser::IID) }.ok()
}

/// Copy a shell-allocated `PWSTR` and release the native buffer.
///
/// `IShellItem::GetDisplayName` allocates with `CoTaskMemAlloc`; `to_string`
/// only copies, so the buffer has to be freed exactly once afterwards.
fn take_pwstr(value: PWSTR) -> String {
    // SAFETY: `value` is owned by us; free it once, after the copy.
    let result = unsafe { value.to_string() };
    unsafe { CoTaskMemFree(Some(value.0 as *const core::ffi::c_void)) };
    result.unwrap_or_default()
}

fn view_folder_path(shell_view: IShellView) -> String {
    let mut path = String::new();

    let folder_view = match shell_view.cast::<IFolderView>() {
        Ok(folder_view) => folder_view,
        Err(_) => return path,
    };
    let folder = match unsafe { folder_view.GetFolder::<IShellItem>() } {
        Ok(folder) => folder,
        Err(_) => return path,
    };

    // Prefer the file system path, then fall back to the parsing name.
    if let Ok(display_name) = unsafe { folder.GetDisplayName(SIGDN_FILESYSPATH) } {
        path = take_pwstr(display_name);
    } else if let Ok(display_name) = unsafe { folder.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING) } {
        path = take_pwstr(display_name);
    }

    path
}

fn explorer_folder_path(fg: HWND) -> Option<PathBuf> {
    let shell_windows: IShellWindows =
        match unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER) } {
            Ok(shell_windows) => shell_windows,
            Err(e) => {
                warn!("Failed to create ShellWindows instance: {:?}", e);
                return None;
            }
        };

    let (dispatch, browser) = match find_browser(&shell_windows, fg) {
        Some(browser) => browser,
        None => {
            warn!("No shell window matches the foreground window");
            return None;
        }
    };

    let path = folder_path(&dispatch);
    if !path.is_empty() {
        return Some(PathBuf::from(path));
    }

    warn!("Folder self path is empty, falling back to shell view folder");
    let shell_view = match unsafe { browser.QueryActiveShellView() } {
        Ok(shell_view) => shell_view,
        Err(e) => {
            warn!("Failed to query active shell view: {:?}", e);
            return None;
        }
    };
    let path = view_folder_path(shell_view);
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}
