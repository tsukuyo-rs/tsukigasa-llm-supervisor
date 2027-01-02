//! Tsukigasa LLM Supervisor（月暈） - Windows ネイティブ タスクトレイ常駐ランチャー (`tsukigasa-llm-supervisor-tray.exe`)
//!
//! 外部クレート依存ゼロ（純 `std` + Win32 FFI のみ）・`windows_subsystem = "windows"` により
//! コンソールウィンドウを一切表示せず通知領域（タスクトレイ）へ常駐する。

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("tsukigasa-llm-supervisor-tray は Windows 専用です。");
}

#[cfg(windows)]
#[path = "../win_notify.rs"]
mod win_notify_shared;

#[cfg(windows)]
mod win_tray {
    use super::win_notify_shared::imp::{
        copy_wide_truncated, parse_alerts_response, show_tray_balloon, to_wide,
        Shell_NotifyIconW, Hicon, Hinstance, Hmenu, Hwnd, Msg, NotifyIconDataW, Point,
        WndClassW, IDI_APPLICATION, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
        TRAY_MUTEX_NAME, WM_ALERT_NOTIFY, WM_DESTROY, WM_TRAYICON,
    };
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    const UI_HOST: &str = "127.0.0.1";
    const UI_PORT: u16 = 18081;
    const UI_URL: &str = "http://127.0.0.1:18081/";

    const WM_COMMAND: u32 = 0x0111;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;
    const WM_RBUTTONUP: u32 = 0x0205;

    const MF_STRING: u32 = 0x0000_0000;
    const MF_SEPARATOR: u32 = 0x0000_0800;
    const MF_CHECKED: u32 = 0x0000_0008;
    const MF_UNCHECKED: u32 = 0x0000_0000;
    const TPM_RIGHTALIGN: u32 = 0x0008;
    const TPM_BOTTOMALIGN: u32 = 0x0020;

    const IDM_OPEN_UI: usize = 1001;
    const IDM_UNLOAD_ALL: usize = 1002;
    const IDM_RESTART: usize = 1003;
    const IDM_AUTOSTART: usize = 1004;
    const IDM_EXIT: usize = 1005;
    const IDM_TOGGLE_NOTIFY: usize = 1006;

    const SW_SHOWNORMAL: i32 = 1;
    const ERROR_ALREADY_EXISTS: u32 = 183;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    const HKEY_CURRENT_USER: isize = -2147483647; // 0x80000001
    const KEY_READ: u32 = 0x0002_0019;
    const KEY_WRITE: u32 = 0x0002_0006;
    const REG_SZ: u32 = 1;

    const MB_OK: u32 = 0x0000_0000;
    const MB_ICONERROR: u32 = 0x0000_0010;

    type Hkey = isize;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
        fn CreateMutexW(
            lp_mutex_attributes: *mut c_void,
            b_initial_owner: i32,
            lp_name: *const u16,
        ) -> isize;
        fn GetLastError() -> u32;
        fn CloseHandle(h_object: isize) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassW(lp_wnd_class: *const WndClassW) -> u16;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: Hwnd,
            h_menu: Hmenu,
            h_instance: Hinstance,
            lp_param: *mut c_void,
        ) -> Hwnd;
        fn DefWindowProcW(hwnd: Hwnd, msg: u32, w_param: usize, l_param: isize) -> isize;
        fn DestroyWindow(hwnd: Hwnd) -> i32;
        fn PostQuitMessage(n_exit_code: i32);
        fn PostMessageW(hwnd: Hwnd, msg: u32, w_param: usize, l_param: isize) -> i32;
        fn GetMessageW(lp_msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
        fn TranslateMessage(lp_msg: *const Msg) -> i32;
        fn DispatchMessageW(lp_msg: *const Msg) -> isize;
        fn LoadIconW(h_instance: Hinstance, lp_icon_name: *const u16) -> Hicon;
        fn CreatePopupMenu() -> Hmenu;
        fn AppendMenuW(h_menu: Hmenu, u_flags: u32, u_id_new_item: usize, lp_new_item: *const u16)
            -> i32;
        fn DestroyMenu(h_menu: Hmenu) -> i32;
        fn SetForegroundWindow(hwnd: Hwnd) -> i32;
        fn GetCursorPos(lp_point: *mut Point) -> i32;
        fn TrackPopupMenu(
            h_menu: Hmenu,
            u_flags: u32,
            x: i32,
            y: i32,
            n_reserved: i32,
            hwnd: Hwnd,
            prc_rect: *const c_void,
        ) -> i32;
        fn MessageBoxW(
            hwnd: Hwnd,
            lp_text: *const u16,
            lp_caption: *const u16,
            u_type: u32,
        ) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: Hwnd,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(
            h_key: Hkey,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            phk_result: *mut Hkey,
        ) -> i32;
        fn RegQueryValueExW(
            h_key: Hkey,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            h_key: Hkey,
            lp_value_name: *const u16,
            reserved: u32,
            dw_type: u32,
            lp_data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegDeleteValueW(h_key: Hkey, lp_value_name: *const u16) -> i32;
        fn RegCloseKey(h_key: Hkey) -> i32;
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct TrayAlert {
        is_error: bool,
        message: String,
    }

    static CHILD_PROC: OnceLock<Mutex<Option<Child>>> = OnceLock::new();
    static NOTIFY_ENABLED: AtomicBool = AtomicBool::new(true);
    static POLL_RUNNING: AtomicBool = AtomicBool::new(true);
    static PENDING_ALERTS: OnceLock<Mutex<VecDeque<TrayAlert>>> = OnceLock::new();

    fn child_slot() -> &'static Mutex<Option<Child>> {
        CHILD_PROC.get_or_init(|| Mutex::new(None))
    }

    fn alert_queue() -> &'static Mutex<VecDeque<TrayAlert>> {
        PENDING_ALERTS.get_or_init(|| Mutex::new(VecDeque::new()))
    }

    fn send_local_http_body(method: &str, path: &str, timeout_ms: u64) -> Option<String> {
        let addr = SocketAddr::from(([127, 0, 0, 1], UI_PORT));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms)).ok()?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(timeout_ms)));
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {UI_HOST}:{UI_PORT}\r\nOrigin: http://{UI_HOST}:{UI_PORT}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).ok()?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).ok()?;
        let text = String::from_utf8_lossy(&raw);
        let (head, body) = text.split_once("\r\n\r\n")?;
        if !head.contains(" 200 ") && !head.contains(" 202 ") {
            return None;
        }
        Some(body.to_string())
    }

    fn spawn_alert_poller(hwnd_val: usize) {
        std::thread::spawn(move || {
            let mut since_seq: u64 = 0;
            // 起動直後の過去履歴連打を防ぐため初回に最新 seq のみ同期する
            if let Some(body) = send_local_http_body("GET", "/api/alerts?since_seq=0", 1500) {
                let (latest, _) = parse_alerts_response(&body);
                since_seq = latest;
            }
            while POLL_RUNNING.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(3));
                if !POLL_RUNNING.load(Ordering::Relaxed) {
                    break;
                }
                if !NOTIFY_ENABLED.load(Ordering::Relaxed) {
                    continue;
                }
                let path = format!("/api/alerts?since_seq={since_seq}");
                let Some(body) = send_local_http_body("GET", &path, 1500) else {
                    continue;
                };
                let (latest, alerts) = parse_alerts_response(&body);
                if latest > since_seq {
                    since_seq = latest;
                }
                if alerts.is_empty() {
                    continue;
                }
                if let Ok(mut q) = alert_queue().lock() {
                    for (is_error, message) in alerts {
                        if q.len() >= 16 {
                            q.pop_front();
                        }
                        q.push_back(TrayAlert { is_error, message });
                    }
                }
                unsafe {
                    PostMessageW(hwnd_val as Hwnd, WM_ALERT_NOTIFY, 0, 0);
                }
            }
        });
    }

    fn open_url_in_browser(url: &str) {
        let op = to_wide("open");
        let target = to_wide(url);
        unsafe {
            ShellExecuteW(
                ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                ptr::null(),
                ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }

    fn show_error_box(msg: &str) {
        let text = to_wide(msg);
        let cap = to_wide("Tsukigasa LLM Supervisor");
        unsafe {
            MessageBoxW(ptr::null_mut(), text.as_ptr(), cap.as_ptr(), MB_OK | MB_ICONERROR);
        }
    }

    /// ローカル HTTP リクエストを軽量送信する（外部クレート不要）
    fn send_local_http(method: &str, path: &str, timeout_ms: u64) -> bool {
        let addr = SocketAddr::from(([127, 0, 0, 1], UI_PORT));
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms))
        else {
            return false;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(timeout_ms)));
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {UI_HOST}:{UI_PORT}\r\nOrigin: http://{UI_HOST}:{UI_PORT}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        if stream.write_all(req.as_bytes()).is_err() {
            return false;
        }
        let mut buf = [0u8; 64];
        match stream.read(&mut buf) {
            Ok(n) if n > 0 => {
                let head = String::from_utf8_lossy(&buf[..n]);
                head.contains(" 200 ") || head.contains(" 202 ")
            }
            _ => false,
        }
    }

    fn is_supervisor_alive() -> bool {
        send_local_http("GET", "/api/resources", 1200)
    }

    fn resolve_supervisor_exe() -> Option<PathBuf> {
        let self_exe = std::env::current_exe().ok()?;
        let self_dir = self_exe.parent()?;
        let candidates = [
            self_dir.join("tsukigasa-llm-supervisor.exe"),
            self_dir.join("..").join("tsukigasa-llm-supervisor.exe"),
            self_dir
                .join("..")
                .join("..")
                .join("target")
                .join("release")
                .join("tsukigasa-llm-supervisor.exe"),
            self_dir
                .join("..")
                .join("..")
                .join("target")
                .join("debug")
                .join("tsukigasa-llm-supervisor.exe"),
        ];
        for c in candidates {
            if c.is_file() {
                return Some(c);
            }
        }
        None
    }

    fn resolve_work_dir(exe: &Path) -> PathBuf {
        let Some(parent) = exe.parent() else {
            return PathBuf::from(".");
        };
        // `target/release` または `target/debug` 配下から起動した場合はリポジトリルートを作業ディレクトリにする
        if let Some(p_name) = parent.file_name().and_then(|s| s.to_str()) {
            if p_name.eq_ignore_ascii_case("release") || p_name.eq_ignore_ascii_case("debug") {
                if let Some(grand) = parent.parent() {
                    if grand
                        .file_name()
                        .and_then(|s| s.to_str())
                        .map(|s| s.eq_ignore_ascii_case("target"))
                        .unwrap_or(false)
                    {
                        if let Some(root) = grand.parent() {
                            return root.to_path_buf();
                        }
                    }
                }
            }
        }
        parent.to_path_buf()
    }

    fn start_supervisor_process() -> bool {
        if is_supervisor_alive() {
            return true;
        }
        let Some(exe) = resolve_supervisor_exe() else {
            show_error_box(
                "tsukigasa-llm-supervisor.exe が見つかりませんでした。同じフォルダに配置されているか確認してください。",
            );
            return false;
        };
        let work_dir = resolve_work_dir(&exe);
        let mut cmd = Command::new(&exe);
        cmd.current_dir(work_dir).creation_flags(CREATE_NO_WINDOW);
        match cmd.spawn() {
            Ok(child) => {
                if let Ok(mut g) = child_slot().lock() {
                    *g = Some(child);
                }
                true
            }
            Err(e) => {
                show_error_box(&format!(
                    "tsukigasa-llm-supervisor.exe の起動に失敗しました: {e}"
                ));
                false
            }
        }
    }

    fn stop_supervisor_process() {
        let _ = send_local_http("POST", "/api/shutdown", 3000);
        std::thread::sleep(Duration::from_millis(1200));
        if let Ok(mut g) = child_slot().lock() {
            if let Some(mut ch) = g.take() {
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }
    }

    const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const RUN_VALUE_NAME: &str = "TsukigasaLlmSupervisor";

    fn is_autostart_enabled() -> bool {
        let sub = to_wide(RUN_SUBKEY);
        let name = to_wide(RUN_VALUE_NAME);
        let mut hkey: Hkey = 0;
        unsafe {
            if RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
                return false;
            }
            let mut size: u32 = 0;
            let rc = RegQueryValueExW(
                hkey,
                name.as_ptr(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut size,
            );
            RegCloseKey(hkey);
            rc == 0
        }
    }

    fn set_autostart_enabled(enable: bool) {
        let sub = to_wide(RUN_SUBKEY);
        let name = to_wide(RUN_VALUE_NAME);
        let mut hkey: Hkey = 0;
        unsafe {
            if RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, KEY_WRITE, &mut hkey) != 0 {
                return;
            }
            if enable {
                if let Ok(self_exe) = std::env::current_exe() {
                    let quoted = format!("\"{}\"", self_exe.display());
                    let wide = to_wide(&quoted);
                    let byte_len = (wide.len() * std::mem::size_of::<u16>()) as u32;
                    RegSetValueExW(
                        hkey,
                        name.as_ptr(),
                        0,
                        REG_SZ,
                        wide.as_ptr() as *const u8,
                        byte_len,
                    );
                }
            } else {
                RegDeleteValueW(hkey, name.as_ptr());
            }
            RegCloseKey(hkey);
        }
    }

    fn show_context_menu(hwnd: Hwnd) {
        unsafe {
            let hmenu = CreatePopupMenu();
            if hmenu.is_null() {
                return;
            }
            let l_open = to_wide("監視ダッシュボードを開く");
            let l_unload = to_wide("モデルを完全解放 (VRAM+RAM)");
            let l_restart = to_wide("スーパーバイザーを再起動");
            let l_notify = to_wide("異常通知を有効にする");
            let l_auto = to_wide("Windows 起動時に自動起動");
            let l_exit = to_wide("安全終了");

            AppendMenuW(hmenu, MF_STRING, IDM_OPEN_UI, l_open.as_ptr());
            AppendMenuW(hmenu, MF_STRING, IDM_UNLOAD_ALL, l_unload.as_ptr());
            AppendMenuW(hmenu, MF_STRING, IDM_RESTART, l_restart.as_ptr());
            AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
            let notify_flag = if NOTIFY_ENABLED.load(Ordering::Relaxed) {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING | MF_UNCHECKED
            };
            AppendMenuW(hmenu, notify_flag, IDM_TOGGLE_NOTIFY, l_notify.as_ptr());
            let auto_flag = if is_autostart_enabled() {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING | MF_UNCHECKED
            };
            AppendMenuW(hmenu, auto_flag, IDM_AUTOSTART, l_auto.as_ptr());
            AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
            AppendMenuW(hmenu, MF_STRING, IDM_EXIT, l_exit.as_ptr());

            let mut pt = Point { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            SetForegroundWindow(hwnd);
            TrackPopupMenu(
                hmenu,
                TPM_RIGHTALIGN | TPM_BOTTOMALIGN,
                pt.x,
                pt.y,
                0,
                hwnd,
                ptr::null(),
            );
            DestroyMenu(hmenu);
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: Hwnd,
        msg: u32,
        w_param: usize,
        l_param: isize,
    ) -> isize {
        match msg {
            WM_TRAYICON => {
                let ev = (l_param as u32) & 0xFFFF;
                if ev == WM_LBUTTONDBLCLK {
                    open_url_in_browser(UI_URL);
                } else if ev == WM_RBUTTONUP {
                    show_context_menu(hwnd);
                }
                0
            }
            WM_ALERT_NOTIFY => {
                let h_icon = LoadIconW(ptr::null_mut(), IDI_APPLICATION as *const u16);
                let next = alert_queue().lock().ok().and_then(|mut q| q.pop_front());
                if let Some(alert) = next {
                    show_tray_balloon(hwnd, h_icon, alert.is_error, &alert.message);
                    // 残件があれば連続通知しないよう少し間隔を空けて次回以降に流す
                }
                0
            }
            WM_COMMAND => {
                let cmd_id = w_param & 0xFFFF;
                match cmd_id {
                    IDM_OPEN_UI => open_url_in_browser(UI_URL),
                    IDM_UNLOAD_ALL => {
                        let _ = send_local_http("POST", "/api/models/unload_all?mode=all", 15000);
                    }
                    IDM_RESTART => {
                        stop_supervisor_process();
                        std::thread::sleep(Duration::from_millis(400));
                        let _ = start_supervisor_process();
                    }
                    IDM_TOGGLE_NOTIFY => {
                        let cur = NOTIFY_ENABLED.load(Ordering::Relaxed);
                        NOTIFY_ENABLED.store(!cur, Ordering::Relaxed);
                    }
                    IDM_AUTOSTART => {
                        let cur = is_autostart_enabled();
                        set_autostart_enabled(!cur);
                    }
                    IDM_EXIT => {
                        POLL_RUNNING.store(false, Ordering::Relaxed);
                        stop_supervisor_process();
                        DestroyWindow(hwnd);
                    }
                    _ => {}
                }
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, w_param, l_param),
        }
    }

    pub fn run() {
        // 多重起動防止 Mutex
        let mutex_name = to_wide(TRAY_MUTEX_NAME);
        let h_mutex = unsafe { CreateMutexW(ptr::null_mut(), 1, mutex_name.as_ptr()) };
        if h_mutex != 0 && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(h_mutex);
            }
            open_url_in_browser(UI_URL);
            return;
        }

        if !start_supervisor_process() {
            if h_mutex != 0 {
                unsafe {
                    CloseHandle(h_mutex);
                }
            }
            return;
        }

        let class_name = to_wide("TsukuyomiTsukigasaLlmSupervisorTrayClass");
        let win_title = to_wide("Tsukigasa LLM Supervisor");
        let h_instance = unsafe { GetModuleHandleW(ptr::null()) };
        let h_icon = unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION as *const u16) };

        let wc = WndClassW {
            style: 0,
            lpfn_wnd_proc: wnd_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance,
            h_icon,
            h_cursor: ptr::null_mut(),
            hbr_background: ptr::null_mut(),
            lpsz_menu_name: ptr::null(),
            lpsz_class_name: class_name.as_ptr(),
        };
        unsafe {
            RegisterClassW(&wc);
        }

        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                win_title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                h_instance,
                ptr::null_mut(),
            )
        };
        if hwnd.is_null() {
            stop_supervisor_process();
            if h_mutex != 0 {
                unsafe {
                    CloseHandle(h_mutex);
                }
            }
            return;
        }

        let mut tip_buf = [0u16; 128];
        copy_wide_truncated(&mut tip_buf, "Tsukigasa LLM Supervisor (ダブルクリックでUIを開く)");

        let mut nid = NotifyIconDataW {
            cb_size: std::mem::size_of::<NotifyIconDataW>() as u32,
            h_wnd: hwnd,
            u_id: 1,
            u_flags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            u_callback_message: WM_TRAYICON,
            h_icon,
            sz_tip: tip_buf,
            dw_state: 0,
            dw_state_mask: 0,
            sz_info: [0u16; 256],
            u_timeout_or_version: 0,
            sz_info_title: [0u16; 64],
            dw_info_flags: 0,
            guid_item: [0u8; 16],
            h_balloon_icon: ptr::null_mut(),
        };

        unsafe {
            Shell_NotifyIconW(NIM_ADD, &mut nid);
        }
        spawn_alert_poller(hwnd as usize);

        let mut msg = Msg {
            hwnd: ptr::null_mut(),
            message: 0,
            w_param: 0,
            l_param: 0,
            time: 0,
            pt: Point { x: 0, y: 0 },
            l_private: 0,
        };
        unsafe {
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            POLL_RUNNING.store(false, Ordering::Relaxed);
            Shell_NotifyIconW(NIM_DELETE, &mut nid);
            if h_mutex != 0 {
                CloseHandle(h_mutex);
            }
        }
    }
}

#[cfg(windows)]
fn main() {
    win_tray::run();
}
