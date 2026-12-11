//! Windows implementation using the Shell namespace, AppModel activation,
//! process snapshots, and visible top-level window ownership.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use openuu_windows_capture::{CaptureEvent, CaptureOptions, CaptureSession};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT, RPC_E_CHANGED_MODE};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToString};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, CoCreateGuid, CoCreateInstance, CoTaskMemFree,
    IBindCtx, IPersistFile, STGM_READ,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetProcessWindowStation,
    GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, GetProcessId, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_SINGLETHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::Shell::{
    ACTIVATEOPTIONS, ApplicationActivationManager, FOLDERID_AppsFolder,
    IApplicationActivationManager, IEnumIDList, ILCombine, IShellFolder, IShellLinkDataList,
    IShellLinkW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHCONTF_FOLDERS, SHCONTF_NONFOLDERS,
    SHELLEXECUTEINFOW, SHGetDesktopFolder, SHGetKnownFolderIDList, SHGetNameFromIDList,
    SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_NORMALDISPLAY, ShellExecuteExW, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible,
};
use windows::core::{BOOL as CoreBool, IInspectable, IUnknown, Interface, PCWSTR, PWSTR, factory};

use crate::catalog::{check_readable_root, scan_shortcuts};
use crate::manifest::{
    AppEntry, LaunchSpec, RawShortcut, RunningProcess, Scope, base_name_key,
    is_valid_app_user_model_id, parse_apps_folder_launch_args,
};
use crate::platform::{
    HostPlatform, WindowOwner, WindowOwnerMatch, WindowTokens, select_window_owner_pid,
    validate_interactive_desktop, win32_window_matches,
};
use crate::protocol::{BridgePermissions, WindowEntryView};

const DISCOVERY_TTL: Duration = Duration::from_secs(5);
const WINDOW_LOOKUP_TIMEOUT: Duration = Duration::from_secs(6);
const WINDOW_LOOKUP_POLL: Duration = Duration::from_millis(150);
const PKEY_APPUSERMODEL_ID: windows::Win32::Foundation::PROPERTYKEY =
    windows::Win32::Foundation::PROPERTYKEY {
        fmtid: windows::core::GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
        pid: 5,
    };

#[derive(Debug, Clone)]
struct ProcessInfo {
    base_name: String,
}

/// Reject services and other processes without an actual interactive desktop.
fn ensure_interactive_session() -> Result<(), String> {
    let mut session_id = 0u32;
    unsafe { ProcessIdToSessionId(std::process::id(), &mut session_id) }
        .map_err(|err| format!("ProcessIdToSessionId failed: {err}"))?;
    let station = unsafe { GetProcessWindowStation() }
        .map_err(|err| format!("GetProcessWindowStation failed: {err}"))?;
    let station_name = user_object_name(HANDLE(station.0))?;

    let thread_id = unsafe { GetCurrentThreadId() };
    let desktop = unsafe { GetThreadDesktop(thread_id) }
        .map_err(|err| format!("GetThreadDesktop failed: {err}"))?;
    let desktop_name = user_object_name(HANDLE(desktop.0))?;

    validate_interactive_desktop(session_id, &station_name, &desktop_name).map_err(str::to_string)
}

fn user_object_name(handle: HANDLE) -> Result<String, String> {
    let mut buffer = [0u16; 256];
    unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            (buffer.len() * std::mem::size_of::<u16>()) as u32,
            None,
        )
    }
    .map_err(|err| format!("GetUserObjectInformationW(UOI_NAME) failed: {err}"))?;
    Ok(String::from_utf16_lossy(trim_at_nul(&buffer)))
}

struct RegisteredWindow {
    token: u32,
    item: GraphicsCaptureItem,
    closed: Arc<AtomicBool>,
    closed_event: i64,
}

impl Drop for RegisteredWindow {
    fn drop(&mut self) {
        let _ = self.item.RemoveClosed(self.closed_event);
    }
}

type MediaSink = Arc<dyn Fn(&CaptureEvent) -> Result<(), String> + Send + Sync>;

struct ActiveCapture {
    pid: i32,
    window_id: u32,
    alive: Arc<AtomicBool>,
    session: CaptureSession,
    injector: crate::input::executor::WindowInputInjector,
}

/// The bridge runs in the interactive user's session. Its thread owns an STA
/// for both Shell COM APIs and Windows Graphics Capture.
pub struct WindowsPlatform {
    discovery: Option<(Instant, Vec<RawShortcut>)>,
    windows: HashMap<WindowOwner, RegisteredWindow>,
    tokens: WindowTokens,
    media_sink: MediaSink,
    capture: Option<ActiveCapture>,
    clipboard: Option<crate::clipboard::ClipboardOwner>,
}

impl WindowsPlatform {
    pub fn new(media_sink: MediaSink) -> Result<Self, String> {
        ensure_interactive_session()?;
        if let Err(err) = unsafe { RoInitialize(RO_INIT_SINGLETHREADED) } {
            if err.code() == RPC_E_CHANGED_MODE {
                return Err(
                    "COM thread is already initialized with an incompatible apartment".into(),
                );
            }
            return Err(format!("RoInitialize failed: {err}"));
        }
        let token_seed = match unsafe { CoCreateGuid() } {
            Ok(guid) => guid.data1,
            Err(err) => {
                unsafe { RoUninitialize() };
                return Err(format!("CoCreateGuid failed: {err}"));
            }
        };
        Ok(Self {
            discovery: None,
            windows: HashMap::new(),
            tokens: WindowTokens::new(token_seed),
            media_sink,
            capture: None,
            clipboard: None,
        })
    }

    fn register_window(
        &mut self,
        owner: WindowOwner,
        interop: &IGraphicsCaptureItemInterop,
    ) -> Result<(), String> {
        let hwnd = HWND(owner.handle as *mut std::ffi::c_void);
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
            .map_err(|err| format!("CreateForWindow failed: {err}"))?;
        let closed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&closed);
        let handler = TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            flag.store(true, Ordering::Release);
            Ok(())
        });
        let closed_event = item
            .Closed(&handler)
            .map_err(|err| format!("window closed handler: {err}"))?;
        let registration = RegisteredWindow {
            token: self.tokens.next()?,
            item,
            closed,
            closed_event,
        };
        let mut current_pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut current_pid)) };
        if current_pid != owner.pid || registration.closed.load(Ordering::Acquire) {
            return Err("window closed while it was being registered".into());
        }
        self.windows.insert(owner, registration);
        Ok(())
    }

    /// Resolves a listed token to the original capture item and verifies its owner.
    pub fn capture_target(
        &self,
        token: u32,
        pid: i32,
    ) -> Result<(isize, GraphicsCaptureItem), String> {
        if pid <= 0 {
            return Err("invalid window owner".into());
        }
        let (owner, registration) = self
            .windows
            .iter()
            .find(|(owner, window)| window.token == token && owner.pid == pid as u32)
            .ok_or_else(|| "unknown window token".to_string())?;
        if registration.closed.load(Ordering::Acquire) {
            return Err("window has closed".into());
        }
        let hwnd = HWND(owner.handle as *mut std::ffi::c_void);
        let mut current_pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut current_pid)) };
        if current_pid != owner.pid {
            return Err("window owner changed".into());
        }
        Ok((owner.handle as isize, registration.item.clone()))
    }

    fn start_menu_dirs(&self) -> Result<Vec<(PathBuf, Scope)>, String> {
        let app_data = std::env::var_os("APPDATA").ok_or_else(|| {
            "APPDATA is missing; no interactive user profile is available".to_string()
        })?;
        let program_data = std::env::var_os("ProgramData").ok_or_else(|| {
            "ProgramData is missing; the public Start Menu cannot be located".to_string()
        })?;
        let dirs = vec![
            (
                PathBuf::from(app_data)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Start Menu")
                    .join("Programs"),
                Scope::User,
            ),
            (
                PathBuf::from(program_data)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Start Menu")
                    .join("Programs"),
                Scope::AllUsers,
            ),
        ];
        for (dir, scope) in &dirs {
            let label = match scope {
                Scope::User => "current-user",
                Scope::AllUsers => "public",
                Scope::AppsFolder => unreachable!(),
            };
            check_readable_root(dir)
                .map_err(|err| format!("{label} Start Menu root is not readable: {err}"))?;
        }
        Ok(dirs)
    }

    fn read_shortcut(&self, link: &Path, scope: Scope) -> Result<Option<RawShortcut>, String> {
        let shell_link: IShellLinkW =
            unsafe { CoCreateInstance(&ShellLink, None::<&IUnknown>, CLSCTX_INPROC_SERVER) }
                .map_err(|err| format!("CoCreateInstance(ShellLink) failed: {err}"))?;
        let persist: IPersistFile = shell_link
            .cast()
            .map_err(|err| format!("IShellLinkW -> IPersistFile failed: {err}"))?;
        let wide_link = wide_null_terminated(link.as_os_str());
        unsafe { persist.Load(PCWSTR(wide_link.as_ptr()), STGM_READ) }
            .map_err(|err| format!("IPersistFile::Load failed: {err}"))?;

        let mut args_buf = [0u16; 32768];
        unsafe { shell_link.GetArguments(&mut args_buf[..]) }
            .map_err(|err| format!("IShellLinkW::GetArguments failed: {err}"))?;
        let arguments = String::from_utf16_lossy(trim_at_nul(&args_buf));
        let name = link
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.is_empty() {
            return Ok(None);
        }

        let mut target_buf = [0u16; 32768];
        unsafe { shell_link.GetPath(&mut target_buf[..], std::ptr::null_mut(), 0) }
            .map_err(|err| format!("IShellLinkW::GetPath failed: {err}"))?;
        let target = PathBuf::from(wide_to_os_string(&target_buf));
        if target.as_os_str().is_empty() || !target.exists() {
            return Ok(None);
        }

        // Store Start Menu shortcuts use explorer.exe as the target and an
        // AppsFolder AUMID plus optional package activation arguments.
        if base_name_key(&target) == "explorer.exe"
            && let Some((app_user_model_id, activation_arguments)) =
                parse_apps_folder_launch_args(&arguments)
        {
            return Ok(Some(RawShortcut {
                name,
                scope,
                launch: LaunchSpec::Uwp {
                    app_user_model_id,
                    arguments: activation_arguments,
                },
            }));
        }

        let mut working_directory_buf = [0u16; 32768];
        unsafe { shell_link.GetWorkingDirectory(&mut working_directory_buf[..]) }
            .map_err(|err| format!("IShellLinkW::GetWorkingDirectory failed: {err}"))?;
        let working_directory = wide_to_os_string(&working_directory_buf);
        let working_directory =
            (!working_directory.is_empty()).then(|| PathBuf::from(working_directory));

        let show_cmd = unsafe { shell_link.GetShowCmd() }
            .map_err(|err| format!("IShellLinkW::GetShowCmd failed: {err}"))?
            .0;
        let link_data: IShellLinkDataList = shell_link
            .cast()
            .map_err(|err| format!("IShellLinkW -> IShellLinkDataList failed: {err}"))?;
        let link_flags = unsafe { link_data.GetFlags() }
            .map_err(|err| format!("IShellLinkDataList::GetFlags failed: {err}"))?;

        Ok(Some(RawShortcut {
            name,
            scope,
            launch: LaunchSpec::Win32Shortcut {
                shortcut_path: link.to_path_buf(),
                target,
                arguments,
                working_directory,
                show_cmd,
                link_flags,
            },
        }))
    }

    /// Enumerates the virtual AppsFolder namespace. Its parsing name contains
    /// the AUMID; the display name is what the controller sees.
    fn discover_apps_folder(&self) -> Result<Vec<RawShortcut>, String> {
        let apps_pidl = unsafe { SHGetKnownFolderIDList(&FOLDERID_AppsFolder, 0, None) }
            .map_err(|err| format!("SHGetKnownFolderIDList(AppsFolder) failed: {err}"))?;
        if apps_pidl.is_null() {
            return Err("AppsFolder returned an empty shell identifier".into());
        }

        let result = (|| {
            let desktop = unsafe { SHGetDesktopFolder() }
                .map_err(|err| format!("SHGetDesktopFolder failed: {err}"))?;
            let folder: IShellFolder =
                unsafe { desktop.BindToObject::<_, IShellFolder>(apps_pidl, None::<&IBindCtx>) }
                    .map_err(|err| format!("binding to AppsFolder failed: {err}"))?;

            let flags = (SHCONTF_FOLDERS.0 | SHCONTF_NONFOLDERS.0) as u32;
            let mut enumerator: Option<IEnumIDList> = None;
            let status =
                unsafe { folder.EnumObjects(HWND(std::ptr::null_mut()), flags, &mut enumerator) };
            if status.is_err() {
                return Err(format!("IShellFolder::EnumObjects failed: {status}"));
            }
            let Some(enumerator) = enumerator else {
                return Ok(Vec::new());
            };

            let mut apps = Vec::new();
            let mut skipped = 0usize;
            loop {
                let mut children = [std::ptr::null_mut()];
                let mut fetched = 0u32;
                let status = unsafe { enumerator.Next(&mut children, Some(&mut fetched)) };
                if fetched == 0 || status.0 == 1 {
                    break;
                }
                if status.is_err() {
                    break;
                }
                let child = children[0];
                if child.is_null() {
                    continue;
                }

                let item = read_apps_folder_item(apps_pidl, child);
                unsafe { CoTaskMemFree(Some(child.cast())) };
                match item {
                    Ok(Some(app)) => apps.push(app),
                    Ok(None) => {}
                    Err(_) => skipped += 1,
                }
            }
            if skipped != 0 {
                eprintln!("openuu-bridge-host: skipped {skipped} unresolvable AppsFolder entries");
            }
            Ok(apps)
        })();

        unsafe { CoTaskMemFree(Some(apps_pidl.cast())) };
        result
    }
}

impl Drop for WindowsPlatform {
    fn drop(&mut self) {
        let _ = self.stop_media();
        self.windows.clear();
        unsafe { RoUninitialize() };
    }
}

fn process_snapshot() -> Result<HashMap<u32, ProcessInfo>, String> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
        .map_err(|err| format!("CreateToolhelp32Snapshot failed: {err}"))?;
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if let Err(err) = unsafe { Process32FirstW(snapshot, &mut entry) } {
        let _ = unsafe { CloseHandle(snapshot) };
        return Err(format!("Process32FirstW failed: {err}"));
    }

    let mut processes = HashMap::new();
    loop {
        processes.insert(
            entry.th32ProcessID,
            ProcessInfo {
                base_name: wide_to_os_string(&entry.szExeFile)
                    .to_string_lossy()
                    .into_owned(),
            },
        );
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
            break;
        }
    }
    let _ = unsafe { CloseHandle(snapshot) };
    Ok(processes)
}

impl HostPlatform for WindowsPlatform {
    fn check_permissions(&mut self) -> Result<BridgePermissions, String> {
        let screen_recording = GraphicsCaptureSession::IsSupported()
            .map_err(|err| format!("checking Windows Graphics Capture failed: {err}"))?;
        // A locked or inaccessible input desktop must never be treated as an
        // interactive desktop. Close the handle even when querying its name fails.
        let screen_locked =
            match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }
            {
                Ok(desktop) => {
                    let name = user_object_name(HANDLE(desktop.0));
                    let _ = unsafe { CloseDesktop(desktop) };
                    !name.is_ok_and(|name| name.eq_ignore_ascii_case("Default"))
                }
                Err(_) => true,
            };
        Ok(BridgePermissions {
            screen_recording,
            accessibility: true,
            screen_locked,
        })
    }

    fn discover(&mut self) -> Result<Vec<RawShortcut>, String> {
        if let Some((at, cached)) = &self.discovery
            && at.elapsed() < DISCOVERY_TTL
        {
            return Ok(cached.clone());
        }

        let mut found = Vec::new();
        for (dir, scope) in self.start_menu_dirs()? {
            let (shortcuts, skipped) = scan_shortcuts(&dir, |link| self.read_shortcut(link, scope));
            if skipped != 0 {
                eprintln!("openuu-bridge-host: skipped {skipped} unreadable Start Menu shortcuts");
            }
            found.extend(shortcuts);
        }

        match self.discover_apps_folder() {
            Ok(apps) => found.extend(apps),
            Err(err) => eprintln!("openuu-bridge-host: AppsFolder discovery unavailable: {err}"),
        }
        self.discovery = Some((Instant::now(), found.clone()));
        Ok(found)
    }

    fn running_processes(&mut self) -> Result<Vec<RunningProcess>, String> {
        process_snapshot().map(|processes| {
            processes
                .into_iter()
                .map(|(pid, process)| {
                    let (path, app_user_model_id) = query_process_identity(pid);
                    RunningProcess {
                        path,
                        app_user_model_id,
                        base_name: process.base_name,
                    }
                })
                .collect()
        })
    }

    fn list_windows(&mut self) -> Result<Vec<WindowEntryView>, String> {
        if !GraphicsCaptureSession::IsSupported()
            .map_err(|err| format!("checking Windows Graphics Capture failed: {err}"))?
        {
            return Err("Windows Graphics Capture is not supported on this system".into());
        }
        let interop: IGraphicsCaptureItemInterop = factory::<GraphicsCaptureItem, _>()
            .map_err(|err| format!("creating window capture factory failed: {err}"))?;
        let owners = visible_window_owners()?;
        let current: HashSet<WindowOwner> = owners.iter().copied().collect();
        self.windows.retain(|owner, window| {
            current.contains(owner) && !window.closed.load(Ordering::Acquire)
        });
        let processes = process_snapshot()?;
        let mut result = Vec::new();
        for owner in owners {
            let Ok(pid) = i32::try_from(owner.pid) else {
                continue;
            };
            let hwnd = HWND(owner.handle as *mut std::ffi::c_void);
            let mut rect = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
                continue;
            }
            let width = i64::from(rect.right) - i64::from(rect.left);
            let height = i64::from(rect.bottom) - i64::from(rect.top);
            if width <= 0 || height <= 0 {
                continue;
            }
            let title_len = unsafe { GetWindowTextLengthW(hwnd) }.clamp(0, 4096) as usize;
            let mut title_buf = vec![0u16; title_len + 1];
            let title_len = unsafe { GetWindowTextW(hwnd, &mut title_buf) }.max(0) as usize;
            let title = String::from_utf16_lossy(&title_buf[..title_len]);
            if !self.windows.contains_key(&owner) {
                if self.tokens.exhausted() {
                    return Err("window token space exhausted; restart the bridge".into());
                }
                if self.register_window(owner, &interop).is_err() {
                    continue;
                }
            }
            let Some(window) = self.windows.get(&owner) else {
                continue;
            };
            if window.closed.load(Ordering::Acquire) {
                continue;
            }
            let app_name = processes
                .get(&owner.pid)
                .map(|process| process.base_name.trim_end_matches(".exe").to_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| title.clone());
            result.push(WindowEntryView {
                window_id: window.token,
                pid,
                app_name,
                title,
                x: f64::from(rect.left),
                y: f64::from(rect.top),
                width: width as f64,
                height: height as f64,
                was_fullscreen: false,
                was_minimized: unsafe { IsIconic(hwnd) }.as_bool(),
                is_on_virtual_display: self.capture.as_ref().is_some_and(|capture| {
                    capture.pid == pid
                        && capture.window_id == window.token
                        && capture.alive.load(Ordering::Acquire)
                }),
            });
        }
        Ok(result)
    }

    fn start_window_media(&mut self, pid: i32, window_id: u32) -> Result<(), String> {
        self.stop_media()?;
        let permissions = self.check_permissions()?;
        if permissions.screen_locked || !permissions.screen_recording {
            return Err("window capture is unavailable on the current desktop".into());
        }
        let (hwnd, item) = self.capture_target(window_id, pid)?;
        let alive = Arc::new(AtomicBool::new(true));
        let ready = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let callback = {
            let alive = Arc::clone(&alive);
            let ready = Arc::clone(&ready);
            let sink = Arc::clone(&self.media_sink);
            Arc::new(move |event: CaptureEvent| {
                if !alive.load(Ordering::Acquire) {
                    return;
                }
                match &event {
                    CaptureEvent::Frame { .. } => {
                        if let Err(error) = sink(&event) {
                            alive.store(false, Ordering::Release);
                            let _ = ready_tx.try_send(Err(error));
                        } else if !ready.swap(true, Ordering::AcqRel) {
                            let _ = ready_tx.try_send(Ok(()));
                        }
                    }
                    CaptureEvent::Error(error) => {
                        alive.store(false, Ordering::Release);
                        let _ = ready_tx.try_send(Err(error.to_string()));
                        if ready.load(Ordering::Acquire) {
                            let _ = sink(&event);
                        }
                    }
                }
            })
        };
        let session = CaptureSession::start_item(hwnd, item, CaptureOptions::default(), callback)
            .map_err(|err| err.to_string())?;
        // The input injector is bound to the very window the capture uses, so
        // input and video always address the same window.
        let target = crate::input::WindowTarget::new(hwnd as usize, pid as u32)
            .map_err(|err| err.to_string())?;
        let mut injector = crate::input::executor::WindowInputInjector::new(target)
            .map_err(|err| err.to_string())?;
        let first_frame = ready_rx.recv_timeout(Duration::from_secs(8));
        match first_frame {
            Ok(Ok(())) if alive.load(Ordering::Acquire) => {
                self.capture = Some(ActiveCapture {
                    pid,
                    window_id,
                    alive,
                    session,
                    injector,
                });
                Ok(())
            }
            result => {
                alive.store(false, Ordering::Release);
                injector.stop();
                session.stop();
                drop(session);
                Err(match result {
                    Ok(Err(error)) => error,
                    Ok(Ok(())) => "window capture ended before it was ready".into(),
                    Err(_) => "window capture did not produce a frame in time".into(),
                })
            }
        }
    }

    fn stop_media(&mut self) -> Result<(), String> {
        if let Some(mut capture) = self.capture.take() {
            capture.alive.store(false, Ordering::Release);
            // Release any key or button the controller left pressed before the
            // capture goes away.
            capture.injector.stop();
            capture.session.stop();
            drop(capture);
        }
        Ok(())
    }

    fn request_keyframe(&mut self) -> Result<(), String> {
        let capture = self
            .capture
            .as_ref()
            .ok_or_else(|| "no window is selected".to_string())?;
        if !capture.alive.load(Ordering::Acquire) {
            return Err("the selected window is no longer available".into());
        }
        capture.session.request_keyframe();
        Ok(())
    }

    fn inject_window_action(
        &mut self,
        pid: i32,
        window_id: u32,
        action: &crate::protocol::WindowAction,
    ) -> Result<(), String> {
        let capture = self
            .capture
            .as_mut()
            .ok_or_else(|| "no window is selected".to_string())?;
        if capture.pid != pid || capture.window_id != window_id {
            return Err("the action does not address the selected window".into());
        }
        if !capture.alive.load(Ordering::Acquire) {
            return Err("the selected window is no longer available".into());
        }
        use crate::input::MouseButton as Button;
        let injector = &mut capture.injector;
        match action {
            crate::protocol::WindowAction::Move { x, y } => injector.move_to(*x, *y),
            crate::protocol::WindowAction::Button { x, y, button, down } => {
                let button = match button.as_str() {
                    "right" => Button::Right,
                    "middle" => Button::Middle,
                    _ => Button::Left,
                };
                injector.button(*x, *y, button, *down)
            }
            crate::protocol::WindowAction::Wheel { dx, dy, precise } => {
                injector.wheel(*dx, *dy, *precise)
            }
            crate::protocol::WindowAction::Key {
                key_code,
                modifiers,
                down,
            } => injector.key(*key_code, *modifiers, *down),
            crate::protocol::WindowAction::Text { text } => injector.text(text),
        }
        .map_err(|err| err.to_string())
    }

    fn set_clipboard(&mut self, text: &str) -> Result<(), String> {
        if self.clipboard.is_none() {
            self.clipboard = Some(crate::clipboard::ClipboardOwner::new()?);
        }
        let owner = self
            .clipboard
            .as_ref()
            .expect("clipboard owner created above");
        owner.set_text(text)
    }

    fn release_stuck_inputs(&mut self) -> Result<(), String> {
        // The daemon calls this at startup. A capture that is still running
        // belongs to a session that ended while a key or a mouse button was
        // down, so the injector has to let go of it.
        if let Some(capture) = self.capture.as_mut() {
            capture.injector.release_stuck_inputs();
        }
        Ok(())
    }

    fn spawn(&mut self, app: &AppEntry) -> Result<u32, String> {
        let windows_before = visible_window_owners()?;
        let previous_handles = windows_before
            .iter()
            .map(|window| window.handle)
            .collect::<HashSet<_>>();

        let launched_pid = match &app.launch {
            LaunchSpec::Win32Shortcut {
                shortcut_path,
                show_cmd,
                ..
            } => launch_shortcut(shortcut_path, *show_cmd)?,
            LaunchSpec::Uwp {
                app_user_model_id,
                arguments,
            } => Some(activate_uwp(app_user_model_id, arguments)?),
        };

        resolve_window_owner_pid(app, launched_pid, &previous_handles)
    }
}

fn launch_shortcut(shortcut_path: &Path, show_cmd: i32) -> Result<Option<u32>, String> {
    let path = wide_null_terminated(shortcut_path.as_os_str());
    let mut info = SHELLEXECUTEINFOW::default();
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI;
    info.lpFile = PCWSTR(path.as_ptr());
    info.nShow = show_cmd;
    unsafe { ShellExecuteExW(&mut info) }
        .map_err(|err| format!("ShellExecuteExW failed: {err}"))?;

    if info.hProcess.is_invalid() {
        return Ok(None);
    }
    let pid = unsafe { GetProcessId(info.hProcess) };
    let _ = unsafe { CloseHandle(info.hProcess) };
    if pid == 0 {
        return Err("Windows returned a process handle but could not determine its PID".into());
    }
    Ok(Some(pid))
}

fn activate_uwp(app_user_model_id: &str, arguments: &str) -> Result<u32, String> {
    if !is_valid_app_user_model_id(app_user_model_id) {
        return Err("invalid locally discovered AppUserModelID".into());
    }
    let manager: IApplicationActivationManager = unsafe {
        CoCreateInstance(
            &ApplicationActivationManager,
            None::<&IUnknown>,
            CLSCTX_LOCAL_SERVER,
        )
    }
    .map_err(|err| format!("creating IApplicationActivationManager failed: {err}"))?;
    let aumid = wide_null_terminated(OsStr::new(app_user_model_id));
    let args_wide = wide_null_terminated(OsStr::new(arguments));
    let args = if arguments.is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR(args_wide.as_ptr())
    };
    let pid =
        unsafe { manager.ActivateApplication(PCWSTR(aumid.as_ptr()), args, ACTIVATEOPTIONS(0)) }
            .map_err(|err| {
                format!("IApplicationActivationManager::ActivateApplication failed: {err}")
            })?;
    if pid == 0 {
        return Err("Windows activated the packaged app but did not return a PID".into());
    }
    Ok(pid)
}

fn resolve_window_owner_pid(
    app: &AppEntry,
    launched_pid: Option<u32>,
    previous_handles: &HashSet<usize>,
) -> Result<u32, String> {
    let deadline = Instant::now() + WINDOW_LOOKUP_TIMEOUT;
    loop {
        let windows = visible_window_owners()?;
        let final_attempt = Instant::now() >= deadline;

        // Refresh identities each pass: a process or window handle can be reused.
        let mut identity_cache: HashMap<u32, (Option<PathBuf>, Option<String>)> = HashMap::new();
        let mut identity_matches = HashSet::new();
        for window in &windows {
            let identity = identity_cache
                .entry(window.pid)
                .or_insert_with(|| query_process_identity(window.pid));
            let is_target = match &app.launch {
                LaunchSpec::Win32Shortcut { target, .. } => {
                    win32_window_matches(window.pid, launched_pid, identity.0.as_deref(), target)
                }
                LaunchSpec::Uwp {
                    app_user_model_id, ..
                } => {
                    if identity
                        .1
                        .as_deref()
                        .is_some_and(|id| id.eq_ignore_ascii_case(app_user_model_id))
                    {
                        true
                    } else {
                        query_window_app_user_model_id(HWND(window.handle as *mut std::ffi::c_void))
                            .as_deref()
                            .is_some_and(|id| id.eq_ignore_ascii_case(app_user_model_id))
                    }
                }
            };
            if is_target {
                identity_matches.insert(window.handle);
            }
        }

        match select_window_owner_pid(
            &windows,
            &identity_matches,
            previous_handles,
            launched_pid,
            final_attempt,
        ) {
            WindowOwnerMatch::Found(pid) => return Ok(pid),
            WindowOwnerMatch::Pending if !final_attempt => sleep(WINDOW_LOOKUP_POLL),
            WindowOwnerMatch::Pending => {
                return Err(
                    "Windows did not expose an unambiguous visible window owner PID".into(),
                );
            }
            WindowOwnerMatch::Ambiguous => {
                return Err(
                    "the visible target windows can not be narrowed to one PID without a window ID"
                        .into(),
                );
            }
            WindowOwnerMatch::Missing => {
                return Err(
                    "activation completed but no visible window with a provable target identity was found"
                        .into(),
                );
            }
        }
    }
}

fn query_window_app_user_model_id(hwnd: HWND) -> Option<String> {
    let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(hwnd) }.ok()?;
    let mut value = unsafe { store.GetValue(&PKEY_APPUSERMODEL_ID) }.ok()?;
    let mut buffer = [0u16; 512];
    let converted = unsafe { PropVariantToString(&value, &mut buffer) };
    let _ = unsafe { PropVariantClear(&mut value) };
    converted.ok()?;
    let id = String::from_utf16_lossy(trim_at_nul(&buffer));
    (!id.is_empty()).then_some(id)
}

fn visible_window_owners() -> Result<Vec<WindowOwner>, String> {
    let mut windows = Vec::new();
    let data = LPARAM((&mut windows as *mut Vec<WindowOwner>) as isize);
    unsafe { EnumWindows(Some(collect_visible_window), data) }
        .map_err(|err| format!("EnumWindows failed: {err}"))?;
    Ok(windows)
}

unsafe extern "system" fn collect_visible_window(hwnd: HWND, data: LPARAM) -> CoreBool {
    let windows = unsafe { &mut *(data.0 as *mut Vec<WindowOwner>) };
    if unsafe { IsWindowVisible(hwnd) }.as_bool() {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid != 0 {
            windows.push(WindowOwner {
                handle: hwnd.0 as usize,
                pid,
            });
        }
    }
    CoreBool(1)
}

/// Reads the image path of a process. Returns `None` when Windows denies
/// process information access.
fn query_process_identity(pid: u32) -> (Option<PathBuf>, Option<String>) {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return (None, None);
        };
        let mut path_buffer = [0u16; 32768];
        let mut path_len = path_buffer.len() as u32;
        let path = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(path_buffer.as_mut_ptr()),
            &mut path_len,
        )
        .ok()
        .map(|_| PathBuf::from(wide_to_os_string(&path_buffer)));
        let app_user_model_id = query_app_user_model_id(handle);
        let _ = CloseHandle(handle);
        (path, app_user_model_id)
    }
}

unsafe fn query_app_user_model_id(process: HANDLE) -> Option<String> {
    let mut length = 0u32;
    let status = unsafe { GetApplicationUserModelId(process, &mut length, None) };
    if status.0 != 122 || length == 0 {
        return None;
    }
    let mut buffer = vec![0u16; length as usize];
    let status = unsafe {
        GetApplicationUserModelId(process, &mut length, Some(PWSTR(buffer.as_mut_ptr())))
    };
    (status.0 == 0).then(|| String::from_utf16_lossy(trim_at_nul(&buffer)))
}

fn read_apps_folder_item(
    parent: *mut windows::Win32::UI::Shell::Common::ITEMIDLIST,
    child: *mut windows::Win32::UI::Shell::Common::ITEMIDLIST,
) -> Result<Option<RawShortcut>, String> {
    let absolute = unsafe { ILCombine(Some(parent), Some(child)) };
    if absolute.is_null() {
        return Err("ILCombine failed".into());
    }
    let result = (|| {
        let name = shell_item_name(absolute, SIGDN_NORMALDISPLAY)?;
        let parsing_name = shell_item_name(absolute, SIGDN_DESKTOPABSOLUTEPARSING)?;
        let Some(app_user_model_id) = parsing_name.rsplit(['\\', '/']).next() else {
            return Ok(None);
        };
        if !is_valid_app_user_model_id(app_user_model_id) {
            return Ok(None);
        }
        Ok(Some(RawShortcut {
            name,
            scope: Scope::AppsFolder,
            launch: LaunchSpec::Uwp {
                app_user_model_id: app_user_model_id.to_string(),
                arguments: String::new(),
            },
        }))
    })();
    unsafe { CoTaskMemFree(Some(absolute.cast())) };
    result
}

fn shell_item_name(
    pidl: *const windows::Win32::UI::Shell::Common::ITEMIDLIST,
    kind: windows::Win32::UI::Shell::SIGDN,
) -> Result<String, String> {
    let name = unsafe { SHGetNameFromIDList(pidl, kind) }
        .map_err(|err| format!("SHGetNameFromIDList failed: {err}"))?;
    if name.is_null() {
        return Err("SHGetNameFromIDList returned an empty string".into());
    }
    let result = unsafe {
        let mut length = 0usize;
        while *name.0.add(length) != 0 {
            length += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(name.0, length))
    };
    unsafe { CoTaskMemFree(Some(name.0.cast())) };
    Ok(result)
}

fn wide_null_terminated(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

fn trim_at_nul(buffer: &[u16]) -> &[u16] {
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    &buffer[..end]
}

fn wide_to_os_string(buffer: &[u16]) -> OsString {
    OsString::from_wide(trim_at_nul(buffer))
}
