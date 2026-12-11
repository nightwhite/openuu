//! Cross-platform bridge tests. The Windows shell and process APIs are faked;
//! no real application or desktop is touched.

use std::path::{Path, PathBuf};

use openuu_windows_host::catalog::scan_shortcuts;
use openuu_windows_host::manifest::{LaunchSpec, RawShortcut, RunningProcess, Scope};
use openuu_windows_host::platform::HostPlatform;
use openuu_windows_host::protocol::BridgePermissions;
use openuu_windows_host::{AppEntryView, WindowEntryView, serve};

struct FakePlatform {
    start_menu: PathBuf,
    processes: Vec<RunningProcess>,
    windows: Vec<WindowEntryView>,
    capture: Option<(i32, u32)>,
    clipboard: Option<String>,
    actions: Vec<(i32, u32, openuu_windows_host::protocol::WindowAction)>,
    released_inputs: u32,
    keyframe_requests: u32,
    screen_locked: bool,
    extra_apps: Vec<RawShortcut>,
    spawns: Vec<LaunchSpec>,
    next_pid: u32,
}

impl FakePlatform {
    fn new(start_menu: PathBuf) -> Self {
        Self {
            start_menu,
            processes: Vec::new(),
            windows: Vec::new(),
            capture: None,
            clipboard: None,
            actions: Vec::new(),
            released_inputs: 0,
            keyframe_requests: 0,
            screen_locked: false,
            extra_apps: Vec::new(),
            spawns: Vec::new(),
            next_pid: 4100,
        }
    }

    fn read_shortcut(link: &Path) -> Result<Option<RawShortcut>, String> {
        let text = std::fs::read_to_string(link).map_err(|err| err.to_string())?;
        let mut target = None;
        let mut arguments = String::new();
        let mut working_directory = None;
        let mut show_cmd = 1;
        for line in text.lines() {
            if let Some(value) = line.strip_prefix("target=") {
                target = Some(PathBuf::from(value));
            } else if let Some(value) = line.strip_prefix("args=") {
                arguments = value.to_string();
            } else if let Some(value) = line.strip_prefix("working_directory=")
                && !value.is_empty()
            {
                working_directory = Some(PathBuf::from(value));
            } else if let Some(value) = line.strip_prefix("show_cmd=") {
                show_cmd = value
                    .parse()
                    .map_err(|err| format!("bad show_cmd: {err}"))?;
            }
        }
        let Some(target) = target else {
            return Err("missing target".into());
        };
        let name = link
            .file_stem()
            .ok_or_else(|| "missing shortcut name".to_string())?
            .to_string_lossy()
            .into_owned();
        Ok(Some(RawShortcut {
            name,
            scope: Scope::User,
            launch: LaunchSpec::Win32Shortcut {
                shortcut_path: link.to_path_buf(),
                target,
                arguments,
                working_directory,
                show_cmd,
                link_flags: 0,
            },
        }))
    }
}

impl HostPlatform for FakePlatform {
    fn check_permissions(&mut self) -> Result<BridgePermissions, String> {
        Ok(BridgePermissions {
            screen_recording: true,
            accessibility: true,
            screen_locked: self.screen_locked,
        })
    }

    fn discover(&mut self) -> Result<Vec<RawShortcut>, String> {
        let (mut apps, _) = scan_shortcuts(&self.start_menu, Self::read_shortcut);
        apps.extend(self.extra_apps.clone());
        Ok(apps)
    }

    fn running_processes(&mut self) -> Result<Vec<RunningProcess>, String> {
        Ok(self.processes.clone())
    }

    fn list_windows(&mut self) -> Result<Vec<WindowEntryView>, String> {
        Ok(self.windows.clone())
    }

    fn start_window_media(&mut self, pid: i32, window_id: u32) -> Result<(), String> {
        if !self
            .windows
            .iter()
            .any(|window| window.pid == pid && window.window_id == window_id)
        {
            return Err("unknown window".into());
        }
        self.capture = Some((pid, window_id));
        Ok(())
    }

    fn stop_media(&mut self) -> Result<(), String> {
        self.capture = None;
        Ok(())
    }

    fn request_keyframe(&mut self) -> Result<(), String> {
        if self.capture.is_none() {
            return Err("no window is selected".into());
        }
        self.keyframe_requests += 1;
        Ok(())
    }

    fn set_clipboard(&mut self, text: &str) -> Result<(), String> {
        self.clipboard = Some(text.to_string());
        Ok(())
    }

    fn release_stuck_inputs(&mut self) -> Result<(), String> {
        self.released_inputs += 1;
        Ok(())
    }

    fn inject_window_action(
        &mut self,
        pid: i32,
        window_id: u32,
        action: &openuu_windows_host::protocol::WindowAction,
    ) -> Result<(), String> {
        if self.capture != Some((pid, window_id)) {
            return Err("the action does not address the selected window".into());
        }
        self.actions.push((pid, window_id, action.clone()));
        Ok(())
    }

    fn spawn(&mut self, app: &openuu_windows_host::AppEntry) -> Result<u32, String> {
        self.spawns.push(app.launch.clone());
        let pid = self.next_pid;
        self.next_pid = self.next_pid.saturating_add(1);
        Ok(pid)
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "openuu-windows-host-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self { path }
    }

    fn write_shortcut(&self, relative: &str, target: &str, arguments: &str) {
        self.write_shortcut_with(relative, target, arguments, "", 1);
    }

    fn write_shortcut_with(
        &self,
        relative: &str,
        target: &str,
        arguments: &str,
        working_directory: &str,
        show_cmd: i32,
    ) {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("shortcut dir");
        }
        std::fs::write(
            &path,
            format!(
                "target={target}\nargs={arguments}\nworking_directory={working_directory}\nshow_cmd={show_cmd}\n"
            ),
        )
        .expect("shortcut");
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn run(platform: &mut FakePlatform, requests: &[&str]) -> Vec<String> {
    let input = format!("{}\n", requests.join("\n"));
    let mut output = Vec::new();
    serve(
        platform,
        std::io::BufReader::new(input.as_bytes()),
        &mut output,
    )
    .expect("bridge run");
    String::from_utf8(output)
        .expect("utf8 output")
        .lines()
        .map(str::to_owned)
        .collect()
}

fn parse(line: &str) -> serde_json::Value {
    serde_json::from_str(line).expect("JSON response")
}

fn sample_menu(dir: &TempDir) {
    dir.write_shortcut("Notepad.lnk", r"C:\Windows\notepad.exe", "");
    dir.write_shortcut("Notepad (copy).lnk", r"C:\Windows\notepad.exe", "");
    dir.write_shortcut("Tools/Calculator.lnk", r"C:\Windows\System32\calc.exe", "");
    dir.write_shortcut("Services.lnk", r"C:\Windows\System32\services.msc", "");
}

#[test]
fn capture_requests_validate_the_target_and_stop_cleanly() {
    let dir = TempDir::new("capture");
    let mut platform = FakePlatform::new(dir.path.clone());
    platform.windows.push(WindowEntryView {
        window_id: 42,
        pid: 1234,
        app_name: "Editor".into(),
        title: "Document".into(),
        x: 0.0,
        y: 0.0,
        width: 800.0,
        height: 600.0,
        was_fullscreen: false,
        was_minimized: false,
        is_on_virtual_display: false,
    });
    let replies = run(
        &mut platform,
        &[
            r#"{"id":1,"op":"start_window_media","pid":1234,"windowID":42}"#,
            r#"{"id":2,"op":"start_window_media","pid":4321,"windowID":42}"#,
            r#"{"id":3,"op":"start_window_media","pid":1234,"windowID":0}"#,
            r#"{"id":4,"op":"stop_media"}"#,
        ],
    );
    assert_eq!(parse(&replies[0])["data"], true);
    assert_eq!(parse(&replies[1])["ok"], false);
    assert_eq!(parse(&replies[2])["ok"], false);
    assert_eq!(parse(&replies[3])["data"], true);
    assert_eq!(platform.capture, None);
}

#[test]
fn keyframe_requests_reach_only_a_live_capture() {
    // Decoder recovery depends on this op: a bridge answering "unknown op"
    // would leave the controller without any way to force an IDR after
    // packet loss.
    let dir = TempDir::new("keyframe");
    let mut platform = FakePlatform::new(dir.path.clone());
    platform.windows.push(WindowEntryView {
        window_id: 42,
        pid: 1234,
        app_name: "Editor".into(),
        title: "Document".into(),
        x: 0.0,
        y: 0.0,
        width: 800.0,
        height: 600.0,
        was_fullscreen: false,
        was_minimized: false,
        is_on_virtual_display: false,
    });
    let replies = run(
        &mut platform,
        &[
            r#"{"id":1,"op":"request_keyframe"}"#,
            r#"{"id":2,"op":"start_window_media","pid":1234,"windowID":42}"#,
            r#"{"id":3,"op":"request_keyframe"}"#,
        ],
    );
    assert_eq!(parse(&replies[0])["ok"], false, "no capture is running yet");
    assert!(
        !replies[0].contains("unknown op"),
        "the op must dispatch to the platform: {}",
        replies[0]
    );
    assert_eq!(parse(&replies[2])["data"], true);
    assert_eq!(platform.keyframe_requests, 1);
}

#[test]
fn clipboard_requests_carry_the_controller_text() {
    let dir = TempDir::new("clipboard");
    let mut platform = FakePlatform::new(dir.path.clone());
    let replies = run(
        &mut platform,
        &[
            r#"{"id":1,"op":"set_clipboard","text":"你好"}"#,
            r#"{"id":2,"op":"set_clipboard"}"#,
        ],
    );
    assert_eq!(parse(&replies[0])["data"], true);
    assert_eq!(parse(&replies[1])["ok"], false);
    assert_eq!(platform.clipboard.as_deref(), Some("你好"));
}

#[test]
fn startup_recovery_can_release_stuck_inputs() {
    // The host daemon calls this op at startup; a bridge that did not know it
    // would answer "unknown op" and the daemon would refuse to start.
    let dir = TempDir::new("release");
    let mut platform = FakePlatform::new(dir.path.clone());
    let replies = run(&mut platform, &[r#"{"id":1,"op":"release_stuck_inputs"}"#]);
    assert_eq!(parse(&replies[0])["data"], true);
    assert_eq!(platform.released_inputs, 1);
}

#[test]
fn window_actions_only_reach_the_window_they_address() {
    let dir = TempDir::new("actions");
    let mut platform = FakePlatform::new(dir.path.clone());
    platform.windows.push(WindowEntryView {
        window_id: 42,
        pid: 1234,
        app_name: "Editor".into(),
        title: "Document".into(),
        x: 0.0,
        y: 0.0,
        width: 800.0,
        height: 600.0,
        was_fullscreen: false,
        was_minimized: false,
        is_on_virtual_display: false,
    });
    let replies = run(
        &mut platform,
        &[
            r#"{"id":1,"op":"start_window_media","pid":1234,"windowID":42}"#,
            r#"{"id":2,"op":"inject_window_action","pid":1234,"windowID":42,"action":{"type":"move","x":0.5,"y":0.25}}"#,
            r#"{"id":3,"op":"inject_window_action","pid":4321,"windowID":42,"action":{"type":"move","x":0.5,"y":0.25}}"#,
            r#"{"id":4,"op":"inject_window_action","pid":1234,"windowID":99,"action":{"type":"move","x":0.5,"y":0.25}}"#,
            r#"{"id":5,"op":"inject_window_action","pid":1234,"windowID":42}"#,
            r#"{"id":6,"op":"inject_window_action","pid":1234,"windowID":42,"action":{"type":"key","keyCode":40,"modifiers":0,"down":true}}"#,
        ],
    );
    assert_eq!(parse(&replies[1])["data"], true);
    assert_eq!(
        parse(&replies[2])["ok"],
        false,
        "another process may not steer the window"
    );
    assert_eq!(
        parse(&replies[3])["ok"],
        false,
        "another window may not be steered"
    );
    assert_eq!(parse(&replies[4])["ok"], false, "an action is required");
    assert_eq!(parse(&replies[5])["data"], true);
    assert_eq!(platform.actions.len(), 2);
    assert_eq!(
        platform.actions[0],
        (
            1234,
            42,
            openuu_windows_host::protocol::WindowAction::Move { x: 0.5, y: 0.25 }
        )
    );
    assert_eq!(
        platform.actions[1],
        (
            1234,
            42,
            openuu_windows_host::protocol::WindowAction::Key {
                key_code: 40,
                modifiers: 0,
                down: true
            }
        )
    );
}

#[test]
fn permission_snapshot_reports_a_locked_desktop() {
    let dir = TempDir::new("permissions");
    let mut platform = FakePlatform::new(dir.path.clone());
    platform.screen_locked = true;
    let response = parse(&run(&mut platform, &[r#"{"id":4,"op":"check_permissions"}"#])[0]);
    assert_eq!(
        response["data"],
        serde_json::json!({
            "screenRecording": true,
            "accessibility": true,
            "screenLocked": true,
        })
    );
}

#[test]
fn list_windows_uses_the_host_daemon_snapshot_format() {
    let dir = TempDir::new("windows");
    let mut platform = FakePlatform::new(dir.path.clone());
    platform.windows.push(WindowEntryView {
        window_id: 42,
        pid: 1234,
        app_name: "Editor".into(),
        title: "Document".into(),
        x: -100.0,
        y: 20.0,
        width: 800.0,
        height: 600.0,
        was_fullscreen: false,
        was_minimized: false,
        is_on_virtual_display: false,
    });
    let response = parse(
        &run(
            &mut platform,
            &[r#"{"id":5,"op":"list_windows","displayID":null}"#],
        )[0],
    );
    assert_eq!(response["id"], 5);
    assert_eq!(response["data"][0]["windowID"], 42);
    assert_eq!(response["data"][0]["pid"], 1234);
    assert_eq!(response["data"][0]["appName"], "Editor");
    assert_eq!(response["data"][0]["x"], -100.0);
    assert_eq!(response["data"][0]["isOnVirtualDisplay"], false);
}

#[test]
fn list_apps_is_sorted_deduplicated_and_path_free() {
    let dir = TempDir::new("list");
    sample_menu(&dir);
    let mut platform = FakePlatform::new(dir.path.clone());

    let lines = run(&mut platform, &[r#"{"id":1,"op":"list_apps"}"#]);
    let response = parse(&lines[0]);
    assert_eq!(response["id"], 1);
    assert_eq!(response["ok"], true);
    let raw = &lines[0];
    assert!(!raw.contains(r"C:\Windows"));
    assert!(!raw.contains("notepad.exe"));
    assert!(!raw.contains("calc.exe"));

    let apps: Vec<AppEntryView> = serde_json::from_value(response["data"].clone()).unwrap();
    assert_eq!(apps.len(), 2);
    assert_eq!(apps[0].name, "Calculator");
    assert_eq!(apps[1].name, "Notepad");
    assert!(apps.iter().all(|app| !app.running));
    assert!(apps.iter().all(|app| app.app_id.len() == 16));
}

#[test]
fn app_id_is_stable_across_different_shortcut_file_locations() {
    let first = TempDir::new("stable-a");
    let second = TempDir::new("stable-b");
    first.write_shortcut_with(
        "Product.lnk",
        r"C:\Apps\product.exe",
        "--account=work",
        r"C:\Data\Work",
        1,
    );
    second.write_shortcut_with(
        "Renamed shortcut.lnk",
        r"c:\apps\PRODUCT.exe",
        "--account=work",
        r"c:\data\work",
        1,
    );
    let get_id = |dir: &TempDir| {
        let mut platform = FakePlatform::new(dir.path.clone());
        let response = parse(&run(&mut platform, &[r#"{"id":1,"op":"list_apps"}"#])[0]);
        let apps: Vec<AppEntryView> = serde_json::from_value(response["data"].clone()).unwrap();
        apps[0].app_id.clone()
    };
    assert_eq!(get_id(&first), get_id(&second));
}

#[test]
fn different_local_shortcut_arguments_and_working_directories_remain_distinct() {
    let dir = TempDir::new("semantics");
    dir.write_shortcut_with(
        "Product - Work.lnk",
        r"C:\Apps\product.exe",
        "--account=work",
        r"C:\Data\Work",
        1,
    );
    dir.write_shortcut_with(
        "Product - Personal.lnk",
        r"C:\Apps\product.exe",
        "--account=personal",
        r"C:\Data\Personal",
        1,
    );
    let mut platform = FakePlatform::new(dir.path.clone());

    let response = parse(&run(&mut platform, &[r#"{"id":1,"op":"list_apps"}"#])[0]);
    let apps: Vec<AppEntryView> = serde_json::from_value(response["data"].clone()).unwrap();
    assert_eq!(apps.len(), 2);
    assert_ne!(apps[0].app_id, apps[1].app_id);

    let app = apps.iter().find(|app| app.name.ends_with("Work")).unwrap();
    let request = format!(r#"{{"id":2,"op":"launch_app","appId":"{}"}}"#, app.app_id);
    let response = parse(&run(&mut platform, &[&request])[0]);
    assert_eq!(response["data"], 4100);
    assert_eq!(platform.spawns.len(), 1);
    assert!(matches!(
        &platform.spawns[0],
        LaunchSpec::Win32Shortcut {
            arguments,
            working_directory: Some(directory),
            show_cmd: 1,
            ..
        } if arguments == "--account=work" && directory == Path::new(r"C:\Data\Work")
    ));
}

#[test]
fn apps_folder_apps_are_listed_without_exposing_aumid_and_launch_with_numeric_pid() {
    let dir = TempDir::new("uwp");
    let mut platform = FakePlatform::new(dir.path.clone());
    platform.extra_apps.push(RawShortcut {
        name: "Calculator".into(),
        scope: Scope::AppsFolder,
        launch: LaunchSpec::Uwp {
            app_user_model_id: "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into(),
            arguments: String::new(),
        },
    });

    let response = parse(&run(&mut platform, &[r#"{"id":7,"op":"list_apps"}"#])[0]);
    assert_eq!(response["ok"], true);
    let raw = response.to_string();
    assert!(!raw.contains("Microsoft.WindowsCalculator"));
    let apps: Vec<AppEntryView> = serde_json::from_value(response["data"].clone()).unwrap();
    assert_eq!(apps.len(), 1);

    let request = format!(
        r#"{{"id":8,"op":"launch_app","appId":"{}"}}"#,
        apps[0].app_id
    );
    let response = parse(&run(&mut platform, &[&request])[0]);
    assert_eq!(response["id"], 8);
    assert_eq!(response["ok"], true);
    assert_eq!(response["data"], 4100);
    assert!(response["data"].is_number());
    assert!(matches!(
        &platform.spawns[0],
        LaunchSpec::Uwp {
            app_user_model_id,
            arguments,
        } if app_user_model_id == "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
            && arguments.is_empty()
    ));
}

#[test]
fn launch_keeps_start_menu_uwp_activation_arguments_local() {
    let dir = TempDir::new("uwp-args");
    let mut platform = FakePlatform::new(dir.path.clone());
    platform.extra_apps.push(RawShortcut {
        name: "Calculator profile".into(),
        scope: Scope::User,
        launch: LaunchSpec::Uwp {
            app_user_model_id: "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into(),
            arguments: "--profile work".into(),
        },
    });

    let response = parse(&run(&mut platform, &[r#"{"id":1,"op":"list_apps"}"#])[0]);
    let serialized = response.to_string();
    assert!(!serialized.contains("--profile work"));
    let apps: Vec<AppEntryView> = serde_json::from_value(response["data"].clone()).unwrap();
    let request = format!(
        r#"{{"id":2,"op":"launch_app","appId":"{}"}}"#,
        apps[0].app_id
    );
    let launched = parse(&run(&mut platform, &[&request])[0]);
    assert_eq!(launched["data"], 4100);
    assert!(matches!(
        &platform.spawns[0],
        LaunchSpec::Uwp {
            app_user_model_id,
            arguments,
        } if app_user_model_id == "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
            && arguments == "--profile work"
    ));
}

#[test]
fn running_win32_and_uwp_entries_are_marked() {
    let dir = TempDir::new("running");
    dir.write_shortcut("Notepad.lnk", r"C:\Windows\notepad.exe", "");
    let mut platform = FakePlatform::new(dir.path.clone());
    platform.extra_apps.push(RawShortcut {
        name: "Calculator".into(),
        scope: Scope::AppsFolder,
        launch: LaunchSpec::Uwp {
            app_user_model_id: "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into(),
            arguments: String::new(),
        },
    });
    platform.processes = vec![
        RunningProcess {
            path: Some(PathBuf::from(r"c:\windows\NOTEPAD.EXE")),
            app_user_model_id: None,
            base_name: "notepad.exe".into(),
        },
        RunningProcess {
            path: None,
            app_user_model_id: Some("microsoft.windowscalculator_8wekyb3d8bbwe!app".into()),
            base_name: "calculator.exe".into(),
        },
    ];

    let response = parse(&run(&mut platform, &[r#"{"id":1,"op":"list_apps"}"#])[0]);
    let apps: Vec<AppEntryView> = serde_json::from_value(response["data"].clone()).unwrap();
    assert!(apps.iter().all(|app| app.running));
}

#[test]
fn unknown_app_id_and_remote_path_or_arguments_cannot_launch_anything() {
    let dir = TempDir::new("arbitrary");
    sample_menu(&dir);
    let mut platform = FakePlatform::new(dir.path.clone());
    let lines = run(
        &mut platform,
        &[
            r#"{"id":1,"op":"launch_app","appId":"deadbeefdeadbeef"}"#,
            r#"{"id":2,"op":"launch_app","appId":"C:\\Windows\\System32\\cmd.exe"}"#,
            r#"{"id":3,"op":"launch_app","appId":"deadbeefdeadbeef","path":"C:\\Windows\\System32\\cmd.exe","args":"/c start calc"}"#,
        ],
    );
    assert_eq!(lines.len(), 3);
    for line in lines {
        assert_eq!(parse(&line)["ok"], false);
    }
    assert!(platform.spawns.is_empty());
}

#[test]
fn a_zero_pid_is_an_error_not_success() {
    let dir = TempDir::new("zero-pid");
    dir.write_shortcut("Notepad.lnk", r"C:\Windows\notepad.exe", "");
    let mut platform = FakePlatform::new(dir.path.clone());
    platform.next_pid = 0;
    let list = parse(&run(&mut platform, &[r#"{"id":1,"op":"list_apps"}"#])[0]);
    let apps: Vec<AppEntryView> = serde_json::from_value(list["data"].clone()).unwrap();
    let request = format!(
        r#"{{"id":2,"op":"launch_app","appId":"{}"}}"#,
        apps[0].app_id
    );
    let response = parse(&run(&mut platform, &[&request])[0]);
    assert_eq!(response["ok"], false);
    assert!(response["data"].is_null());
}

#[test]
fn corrupt_shortcut_is_skipped_while_later_links_are_listed() {
    let dir = TempDir::new("corrupt-link");
    std::fs::write(dir.path.join("A-corrupt.lnk"), b"not a shortcut").unwrap();
    dir.write_shortcut("B-valid.lnk", r"C:\Apps\valid.exe", "");
    let mut platform = FakePlatform::new(dir.path.clone());
    let response = parse(&run(&mut platform, &[r#"{"id":1,"op":"list_apps"}"#])[0]);
    let apps: Vec<AppEntryView> = serde_json::from_value(response["data"].clone()).unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].name, "B-valid");
}

#[test]
fn unknown_ops_and_broken_json_are_reported() {
    let dir = TempDir::new("invalid");
    let mut platform = FakePlatform::new(dir.path.clone());
    let lines = run(
        &mut platform,
        &[
            r#"{"id":1,"op":"take_over_the_machine"}"#,
            "not json at all",
        ],
    );
    assert_eq!(lines.len(), 2);
    assert_eq!(parse(&lines[0])["ok"], false);
    assert_eq!(parse(&lines[1])["ok"], false);
}
