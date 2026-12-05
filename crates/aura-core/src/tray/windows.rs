use crate::errors::Result;
use crate::tray::{SessionStats, TrayEvent};
use anyhow::{anyhow, bail};
use tracing::{info, warn};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    POINT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP, FILE_MAP_READ,
    FILE_MAP_WRITE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW,
    FindWindowW, GetCursorPos, GetWindowLongPtrW, InsertMenuItemW, LoadIconW, LoadImageW,
    PeekMessageW, PostMessageW, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    SetWindowLongPtrW, TrackPopupMenu, TranslateMessage, GWLP_USERDATA, HICON, IDI_APPLICATION,
    IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, MENUITEMINFOW, MFT_SEPARATOR, MFT_STRING, MIIM_FTYPE,
    MIIM_ID, MIIM_STRING, MSG, PM_REMOVE, SW_SHOWNORMAL, TPM_LEFTALIGN, TPM_NOANIMATION,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NCCREATE,
    WM_NCDESTROY, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_EX_NOACTIVATE,
};

const TRAY_ICON_ID: u32 = 1;
const WM_TRAYICON: u32 = WM_APP + 1;
/// Broadcast by Explorer when the taskbar is (re)created. The tray icon is a
/// child of the shell, so an Explorer restart silently drops it; without this
/// the app keeps running with no way to reach it until the process restarts.
static TASKBAR_CREATED_MESSAGE: AtomicU32 = AtomicU32::new(0);
/// Sent by a freshly launched instance to ask the running instance to exit
/// gracefully so the new build can take over the single-instance lock.
const WM_AURA_REQUEST_EXIT: u32 = WM_APP + 2;
/// Sent by a duplicate launch to the running instance so clicking the shortcut
/// always does something visible, even if the notification icon is hidden.
const WM_AURA_SHOW_PICKER: u32 = WM_APP + 3;
const SINGLE_INSTANCE_MUTEX_NAME: &str = "Local\\aura-tray-single-instance";
/// Named pagefile-backed section holding the running instance's version as
/// ASCII. A new instance reads it to decide whether it may take the lock.
const INSTANCE_VERSION_SECTION_NAME: &str = "Local\\aura-tray-single-instance-version";
const INSTANCE_VERSION_SECTION_LEN: usize = 64;
const INSTANCE_VERSION_MAX_TEXT: usize = INSTANCE_VERSION_SECTION_LEN - 1;
const TRAY_REPLACEMENT_TIMEOUT: Duration = Duration::from_secs(15);
const TRAY_ICON_RESOURCE_ID: u16 = 101;
const TRAY_COMMAND_SETTINGS: u32 = 1004;
const TRAY_COMMAND_EXIT: u32 = 1005;
const TRAY_COMMAND_NEXT: u32 = 1006;

/// Opts the process into dark mode so native popup menus render dark.
/// Uses the undocumented `SetPreferredAppMode` export from uxtheme.dll
/// (ordinal 135); without it, TrackPopupMenu stays light-themed with
/// unreadable light text on a white background.
unsafe fn enable_dark_mode_for_menus() {
    let uxtheme = GetModuleHandleW(wide_null("uxtheme.dll").as_ptr());
    if uxtheme.is_null() {
        return;
    }
    let Some(proc) = GetProcAddress(uxtheme, 135usize as *const u8) else {
        return;
    };
    let set_preferred_app_mode: unsafe extern "system" fn(i32) -> i32 =
        std::mem::transmute(proc);
    set_preferred_app_mode(1); // PreferredAppMode::AllowDark
}

pub struct SingleInstanceGuard {
    handle: HANDLE,
    /// Named page-backed section advertising this process's version. Dies with
    /// the guard so a replacement probe never reads a stale version.
    version_section: HANDLE,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
        if !self.version_section.is_null() {
            unsafe {
                CloseHandle(self.version_section);
            }
        }
    }
}

pub fn try_acquire_single_instance() -> Result<Option<SingleInstanceGuard>> {
    let name = wide_null(SINGLE_INSTANCE_MUTEX_NAME);
    let handle = unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        bail!("CreateMutexW failed");
    }

    let last_error = unsafe { GetLastError() };
    if last_error == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(handle);
        }
        return Ok(None);
    }

    let version_section = publish_instance_version();
    Ok(Some(SingleInstanceGuard {
        handle,
        version_section,
    }))
}

/// Publishes our version into a named section so a starting instance can tell
/// which build holds the lock. Best effort: failure only costs the version gate.
fn publish_instance_version() -> HANDLE {
    publish_version_section(INSTANCE_VERSION_SECTION_NAME)
}

/// Publishes `text` into a named pagefile-backed section and returns the section
/// handle. The object disappears once the last handle closes, so keeping the
/// handle alive *is* the advertisement.
fn publish_version_section(name_str: &str) -> HANDLE {
    let name = wide_null(name_str);
    let size: u32 = u32::try_from(INSTANCE_VERSION_SECTION_LEN).unwrap();
    // INVALID_HANDLE_VALUE asks for a pagefile-backed section; the named object
    // disappears once the last handle closes, i.e. when we drop the guard.
    let section = unsafe {
        CreateFileMappingW(
            windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
            ptr::null(),
            PAGE_READWRITE,
            0,
            size,
            name.as_ptr(),
        )
    };
    if section.is_null() {
        warn!("could not publish the instance version (CreateFileMappingW)");
        return section;
    }
    let view = unsafe {
        MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, INSTANCE_VERSION_SECTION_LEN)
    };
    if view.Value.is_null() {
        unsafe {
            CloseHandle(section);
        }
        return ptr::null_mut();
    }
    let text = version_text();
    let mut bytes = [0u8; INSTANCE_VERSION_SECTION_LEN];
    bytes[..text.len()].copy_from_slice(text.as_bytes());
    unsafe {
        ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            view.Value.cast::<u8>(),
            INSTANCE_VERSION_SECTION_LEN,
        );
        UnmapViewOfFile(view);
    }
    section
}

fn version_text() -> String {
    let info = crate::version::get_version();
    let mut text = info.version.clone();
    if !info.version_prerelease.is_empty() {
        text.push('-');
        text.push_str(&info.version_prerelease);
    }
    if text.len() > INSTANCE_VERSION_MAX_TEXT {
        text.truncate(INSTANCE_VERSION_MAX_TEXT);
    }
    text
}

/// The version advertised by the instance currently holding the lock, if any.
/// None means "no channel" — an older build, or an instance that already began
/// releasing its lock.
pub(crate) fn running_instance_version() -> Option<String> {
    read_version_section(INSTANCE_VERSION_SECTION_NAME)
}

/// Reads the version text out of a named instance section, if it exists.
fn read_version_section(name_str: &str) -> Option<String> {
    let name = wide_null(name_str);
    let section = unsafe {
        OpenFileMappingW(
            FILE_MAP_READ as FILE_MAP,
            0,
            name.as_ptr(),
        )
    };
    if section.is_null() {
        return None;
    }
    let view = unsafe { MapViewOfFile(section, FILE_MAP_READ, 0, 0, INSTANCE_VERSION_SECTION_LEN) };
    if view.Value.is_null() {
        unsafe {
            CloseHandle(section);
        }
        return None;
    }
    let bytes =
        unsafe { std::slice::from_raw_parts(view.Value.cast::<u8>(), INSTANCE_VERSION_SECTION_LEN) };
    let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
    let text = String::from_utf8_lossy(&bytes[..end]).trim().to_string();
    unsafe {
        UnmapViewOfFile(view);
        CloseHandle(section);
    }
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Ask a running aura instance (if any) to shut down gracefully and block until
/// its single-instance lock is released, so the caller can take over.
///
/// Returns Ok(true) when the lock came free, Ok(false) when the running
/// instance did not exit within the timeout.
///
/// This powers the "new build replaces the old one" flow: instead of the new
/// process exiting because the lock is held, it signals the existing instance
/// through its tray window and then waits for that instance to drop the mutex.
pub fn request_existing_instance_exit_and_wait() -> Result<bool> {
    let hwnd = unsafe { FindWindowW(wide_null("aura_tray_window").as_ptr(), ptr::null_mut()) };
    if !hwnd.is_null() {
        let _ = unsafe { PostMessageW(hwnd, WM_AURA_REQUEST_EXIT, 0, 0) };
        info!("asked the running aura instance to exit");
    } else {
        warn!("could not locate the running instance window; will just wait for the lock to clear");
    }

    let name = wide_null(SINGLE_INSTANCE_MUTEX_NAME);
    let deadline = Instant::now() + TRAY_REPLACEMENT_TIMEOUT;
    loop {
        let handle = unsafe { CreateMutexW(ptr::null_mut(), 0, name.as_ptr()) };
        if handle.is_null() {
            bail!("CreateMutexW failed while waiting for the existing instance");
        }
        let last_error = unsafe { GetLastError() };
        if last_error == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            thread::sleep(Duration::from_millis(150));
            continue;
        }
        // The lock is now free (and briefly owned by us); release it so the
        // caller's real acquire succeeds.
        unsafe {
            CloseHandle(handle);
        }
        return Ok(true);
    }
}

/// Take the single-instance lock, deciding politely who owns it.
///
/// A strictly newer build asks the running instance to exit gracefully and
/// waits for its lock; an equal or older build never disturbs the running
/// instance and reports that it should stand down.
pub fn claim_single_instance() -> Result<crate::tray::ClaimOutcome> {
    use crate::tray::ClaimOutcome;

    let ours = version_text();
    for attempt in 0..3u32 {
        if let Some(guard) = try_acquire_single_instance()? {
            return Ok(ClaimOutcome::Primary(guard));
        }

        let Some(running) = running_instance_version() else {
            // No version advertised: an older build, or one already releasing
            // the lock. Keep the pre-existing "new replaces whatever runs"
            // behaviour.
            info!("another aura instance holds the lock without advertising a version; requesting graceful exit");
            if !request_existing_instance_exit_and_wait()? {
                return Ok(ClaimOutcome::ReplacedTimedOut);
            }
            continue;
        };

        if crate::version::is_strictly_newer(&ours, &running) {
            info!(
                running_version = %running,
                this_version = %ours,
                "newer aura instance is replacing the running one"
            );
            if !request_existing_instance_exit_and_wait()? {
                return Ok(ClaimOutcome::ReplacedTimedOut);
            }
            continue;
        }

        if attempt == 0 {
            info!(
                running_version = %running,
                this_version = %ours,
                "another aura instance is already running; this one stands down"
            );
        }
        request_existing_instance_show();
        thread::sleep(Duration::from_millis(250));
        if let Some(running) = running_instance_version() {
            if !crate::version::is_strictly_newer(&ours, &running) {
                return Ok(ClaimOutcome::AlreadyRunning { version: running });
            }
        }
    }
    Ok(ClaimOutcome::ReplacedTimedOut)
}

pub struct TrayController {
    shutdown_tx: Sender<()>,
    join_handle: Option<JoinHandle<()>>,
}

/// Ask the already-running instance to bring its window up. A duplicate launch
/// with no window would otherwise just exit silently — which looks like "aura
/// is not running" when the tray icon is hidden.
fn request_existing_instance_show() {
    let class_name = wide_null("aura_tray_window");
    let hwnd = unsafe { FindWindowW(class_name.as_ptr(), ptr::null()) };
    if hwnd.is_null() {
        return;
    }
    unsafe {
        PostMessageW(hwnd, WM_AURA_SHOW_PICKER, 0, 0);
    }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(());
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

pub fn spawn(
    _config_path: PathBuf,
    event_tx: UnboundedSender<TrayEvent>,
    _session_stats: Arc<SessionStats>,
) -> Result<TrayController> {
    let (shutdown_tx, shutdown_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();

    let join_handle = thread::spawn(move || {
        if let Err(error) = run_tray_loop(event_tx, shutdown_rx, ready_tx) {
            tracing::error!(error = %error, "tray loop failed");
        }
    });

    let ready = ready_rx
        .recv()
        .map_err(|_| anyhow!("tray thread terminated during startup"))?;
    ready?;

    Ok(TrayController {
        shutdown_tx,
        join_handle: Some(join_handle),
    })
}

struct WindowData {
    event_tx: UnboundedSender<TrayEvent>,
}

fn run_tray_loop(
    event_tx: UnboundedSender<TrayEvent>,
    shutdown_rx: Receiver<()>,
    ready_tx: Sender<Result<()>>,
) -> Result<()> {
    unsafe {
        enable_dark_mode_for_menus();
    }
    let class_name = wide_null("aura_tray_window");
    let hinstance: HINSTANCE = unsafe { GetModuleHandleW(ptr::null()) };

    let wnd_class = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        lpszClassName: class_name.as_ptr(),
        // The class icon is what Task Manager and Alt-Tab fall back to for
        // this window; without it they show the generic application icon.
        hIcon: load_tray_icon(hinstance),
        ..unsafe { std::mem::zeroed() }
    };
    let atom = unsafe { RegisterClassW(&wnd_class) };
    if atom == 0 {
        let _ = ready_tx.send(Err(anyhow!("RegisterClassW failed")));
        return Ok(());
    }

    let user_data = Box::new(WindowData { event_tx });
    let user_data_ptr = Box::into_raw(user_data);

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            user_data_ptr as *const _,
        )
    };
    if hwnd.is_null() {
        unsafe {
            drop(Box::from_raw(user_data_ptr));
        }
        let _ = ready_tx.send(Err(anyhow!("CreateWindowExW failed")));
        return Ok(());
    }

    let nid = create_notify_icon_data(hwnd, hinstance);
    let add_ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
    if add_ok == 0 {
        unsafe {
            DestroyWindow(hwnd);
        }
        let _ = ready_tx.send(Err(anyhow!("Shell_NotifyIconW(NIM_ADD) failed")));
        return Ok(());
    }
    TASKBAR_CREATED_MESSAGE.store(
        unsafe { RegisterWindowMessageW(wide_null("TaskbarCreated").as_ptr()) },
        Ordering::Relaxed,
    );

    let _ = ready_tx.send(Ok(()));
    tracing::info!("tray icon initialized");

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        while unsafe { PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        if shutdown_rx.try_recv().is_ok() {
            break;
        }

        thread::sleep(Duration::from_millis(50));
    }

    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &nid);
        DestroyWindow(hwnd);
    }
    tracing::info!("tray icon shutdown complete");
    Ok(())
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Explorer restarted and rebuilt the notification area: put our icon back.
    let taskbar_created = TASKBAR_CREATED_MESSAGE.load(Ordering::Relaxed);
    if taskbar_created != 0 && msg == taskbar_created {
        let hinstance = GetModuleHandleW(ptr::null());
        let nid = create_notify_icon_data(hwnd, hinstance);
        if Shell_NotifyIconW(NIM_ADD, &nid) != 0 {
            tracing::info!("explorer restarted; tray icon re-added");
        } else {
            tracing::warn!("explorer restarted but the tray icon could not be re-added");
        }
        return 0;
    }
    match msg {
        WM_NCCREATE => {
            let create_struct =
                lparam as *const windows_sys::Win32::UI::WindowsAndMessaging::CREATESTRUCTW;
            if !create_struct.is_null() {
                let data_ptr = (*create_struct).lpCreateParams as isize;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, data_ptr);
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        WM_AURA_REQUEST_EXIT => {
            if let Some(data) = get_window_data(hwnd) {
                let _ = data.event_tx.send(TrayEvent::Exit);
                tracing::info!("received graceful-exit request from a new aura instance");
            }
            return 0;
        }
        WM_AURA_SHOW_PICKER => {
            if let Some(data) = get_window_data(hwnd) {
                let _ = data.event_tx.send(TrayEvent::OpenWallpaperPicker);
                tracing::info!("duplicate launch asked the running instance to show its window");
            }
            return 0;
        }
        WM_TRAYICON => {
            let event_code = lparam as u32;
            if let Some(data) = get_window_data(hwnd) {
                match event_code {
                    // Both a single left click and a double-click open the
                    // wallpaper picker; the settings page stays reachable from
                    // the picker tab bar and the right-click menu.
                    WM_LBUTTONUP => {
                        let _ = data.event_tx.send(TrayEvent::OpenWallpaperPicker);
                    }
                    WM_LBUTTONDBLCLK => {
                        let _ = data.event_tx.send(TrayEvent::OpenWallpaperPicker);
                    }
                    WM_RBUTTONUP => {
                        show_context_menu(hwnd, data);
                    }
                    _ => {}
                }
            }
            return 0;
        }
        WM_NCDESTROY => {
            let ptr_value = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            if ptr_value != 0 {
                let ptr = ptr_value as *mut WindowData;
                drop(Box::from_raw(ptr));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        _ => {}
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe fn get_window_data(hwnd: HWND) -> Option<&'static mut WindowData> {
    let ptr_value = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if ptr_value == 0 {
        None
    } else {
        Some(&mut *(ptr_value as *mut WindowData))
    }
}

fn create_notify_icon_data(hwnd: HWND, hinstance: HINSTANCE) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAYICON;
    nid.hIcon = load_tray_icon(hinstance);
    let tip = format!("Aura v{}", crate::version::get_version().version_number());
    fill_tip(&mut nid.szTip, &tip);
    nid
}

unsafe fn show_context_menu(hwnd: HWND, data: &mut WindowData) {
    let mut anchor_point: POINT = std::mem::zeroed();
    if GetCursorPos(&mut anchor_point) == 0 {
        tracing::warn!("GetCursorPos failed for tray menu");
        return;
    }

    let menu = CreatePopupMenu();
    if menu.is_null() {
        tracing::warn!("CreatePopupMenu failed");
        return;
    }

    let settings_label = wide_null("设置");
    let exit_label = wide_null("退出");
    let next_label = wide_null("下一张");

    // The right-click menu is intentionally minimal: a left click opens the
    // shared tabbed window, so "设置" repeats that and "下一张" keeps the
    // instant switch reachable without leaving the tray menu.
    let mut position: u32 = 0;
    if !insert_command_menu_item(
        menu,
        position,
        TRAY_COMMAND_NEXT,
        next_label.as_ptr(),
    ) {
        tracing::warn!("failed to add Next tray menu item");
    }
    position += 1;
    if !insert_command_menu_item(
        menu,
        position,
        TRAY_COMMAND_SETTINGS,
        settings_label.as_ptr(),
    ) {
        tracing::warn!("failed to add Settings tray menu item");
    }
    position += 1;
    if !insert_separator_menu_item(menu, position) {
        tracing::warn!("failed to add separator tray menu item");
    }
    position += 1;
    if !insert_command_menu_item(
        menu,
        position,
        TRAY_COMMAND_EXIT,
        exit_label.as_ptr(),
    ) {
        tracing::warn!("failed to add Exit tray menu item");
    }

    SetForegroundWindow(hwnd);
    let selected_command = TrackPopupMenu(
        menu,
        TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NOANIMATION,
        anchor_point.x,
        anchor_point.y,
        0,
        hwnd,
        ptr::null(),
    );
    if selected_command != 0 {
        handle_tray_command(hwnd, data, selected_command as u32);
    }
    PostMessageW(hwnd, WM_NULL, 0, 0);

    DestroyMenu(menu);
}

unsafe fn handle_tray_command(_hwnd: HWND, data: &mut WindowData, command_id: u32) {
    match command_id {
        TRAY_COMMAND_NEXT => {
            let _ = data.event_tx.send(TrayEvent::NextWallpaper);
        }
        TRAY_COMMAND_SETTINGS => {
            let _ = data.event_tx.send(TrayEvent::OpenSettings);
        }
        TRAY_COMMAND_EXIT => {
            let _ = data.event_tx.send(TrayEvent::Exit);
        }
        _ => {}
    }
}

pub fn open_settings(path: &Path) -> Result<()> {
    let operation = wide_null("open");
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let path = wide_null(&path.to_string_lossy());
    let result = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            operation.as_ptr(),
            path.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (result as isize) <= 32 {
        bail!("ShellExecuteW failed to open the Aura settings file");
    }
    Ok(())
}

unsafe fn insert_command_menu_item(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    position: u32,
    command_id: u32,
    label: *const u16,
) -> bool {
    let mut menu_item: MENUITEMINFOW = std::mem::zeroed();
    menu_item.cbSize = size_of::<MENUITEMINFOW>() as u32;
    menu_item.fMask = MIIM_ID | MIIM_STRING | MIIM_FTYPE;
    menu_item.fType = MFT_STRING;
    menu_item.wID = command_id;
    menu_item.dwTypeData = label as *mut u16;
    InsertMenuItemW(menu, position, 1, &menu_item) != 0
}

unsafe fn insert_separator_menu_item(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    position: u32,
) -> bool {
    let mut menu_item: MENUITEMINFOW = std::mem::zeroed();
    menu_item.cbSize = size_of::<MENUITEMINFOW>() as u32;
    menu_item.fMask = MIIM_FTYPE;
    menu_item.fType = MFT_SEPARATOR;
    InsertMenuItemW(menu, position, 1, &menu_item) != 0
}

/// The application icon from the embedded resources (resource ID 101), for
/// window titles, the taskbar and Task Manager. Falls back to the default
/// application icon when the resource is missing.
pub fn load_app_icon() -> HICON {
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
    load_tray_icon(hinstance)
}

fn load_tray_icon(hinstance: HINSTANCE) -> HICON {
    let custom = unsafe {
        LoadImageW(
            hinstance,
            make_int_resource(TRAY_ICON_RESOURCE_ID),
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        ) as HICON
    };
    if !custom.is_null() {
        tracing::info!(
            resource_id = TRAY_ICON_RESOURCE_ID,
            "loaded custom tray icon"
        );
        return custom;
    }

    tracing::warn!(
        resource_id = TRAY_ICON_RESOURCE_ID,
        "custom tray icon not found, falling back to default"
    );
    unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION) }
}

fn make_int_resource(id: u16) -> *const u16 {
    id as usize as *const u16
}

fn fill_tip(buf: &mut [u16], text: &str) {
    if buf.is_empty() {
        return;
    }
    let mut encoded = text.encode_utf16().collect::<Vec<_>>();
    encoded.truncate(buf.len().saturating_sub(1));
    let len = encoded.len();
    buf[..len].copy_from_slice(&encoded);
    buf[len] = 0;
    for item in &mut buf[(len + 1)..] {
        *item = 0;
    }
}

fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_version_disappears_with_the_section_handle() {
        // The version channel lives in the global named-object namespace, so
        // this test publishes to its own section name: while aura itself runs,
        // the real section already exists and reading it by name would return
        // that instance's text instead of ours.
        let name = format!("Local\\aura-version-section-test-{}", std::process::id());
        assert_eq!(
            read_version_section(&name),
            None,
            "control: a fresh section name advertises nothing"
        );
        let section = publish_version_section(&name);
        assert!(!section.is_null(), "publishing the section failed");
        assert_eq!(
            read_version_section(&name).as_deref(),
            Some(version_text().as_str())
        );

        unsafe {
            CloseHandle(section);
        }
        assert_eq!(read_version_section(&name), None);
    }
}
