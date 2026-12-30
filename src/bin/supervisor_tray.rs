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
mod win_tray {
    use std::ffi::c_void;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command};
    use std::ptr;
    use std::sync::{Mutex, OnceLock};
    use std::time::Duration;

    const UI_HOST: &str = "127.0.0.1";
    const UI_PORT: u16 = 18081;
    const UI_URL: &str = "http://127.0.0.1:18081/";

    const WM_DESTROY: u32 = 0x0002;
    const WM_COMMAND: u32 = 0x0111;
    const WM_USER: u32 = 0x0400;
    const WM_TRAYICON: u32 = WM_USER + 1;
    const WM_LBUTTONDBLCLK: u32 = 0x0203;
    const WM_RBUTTONUP: u32 = 0x0205;

    const NIF_MESSAGE: u32 = 0x0000_0001;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;
    const NIM_ADD: u32 = 0x0000_0000;
    const NIM_DELETE: u32 = 0x0000_0002;

    const IDI_APPLICATION: usize = 32512;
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

    const SW_SHOWNORMAL: i32 = 1;
    const ERROR_ALREADY_EXISTS: u32 = 183;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    const HKEY_CURRENT_USER: isize = -2147483647; // 0x80000001
    const KEY_READ: u32 = 0x0002_0019;
    const KEY_WRITE: u32 = 0x0002_0006;
    const REG_SZ: u32 = 1;

    const MB_OK: u32 = 0x0000_0000;
    const MB_ICONERROR: u32 = 0x0000_0010;

    type Hwnd = *mut c_void;
    type Hinstance = *mut c_void;
    type Hicon = *mut c_void;
    type Hmenu = *mut c_void;
    type Handle = *mut c_void;
    type Hkey = isize;

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: Point,
        l_private: u32,
    }

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: Hinstance,
        h_icon: Hicon,
        h_cursor: *mut c_void,
        hbr_background: *mut c_void,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[repr(C)]
    struct NotifyIconDataW {
        cb_size: u32,
        h_wnd: Hwnd,
        u_id: u32,
        u_flags: u32,
        u_callback_message: u32,
        h_icon: Hicon,
        sz_tip: [u16; 128],
        dw_state: u32,
        dw_state_mask: u32,
        sz_info: [u16; 256],
        u_timeout_or_version: u32,
        sz_info_title: [u16; 64],
        dw_info_flags: u32,
        guid_item: [u8; 16],
        h_balloon_icon: Hicon,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
        fn CreateMutexW(
            lp_mutex_attributes: *mut c_void,
            b_initial_owner: i32,
            lp_name: *const u16,
        ) -> Handle;
        fn GetLastError() -> u32;
        fn CloseHandle(h_object: Handle) -> i32;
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
        fn Shell_NotifyIconW(dw_message: u32, lp_data: *mut NotifyIconDataW) -> i32;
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

    static CHILD_PROC: OnceLock<Mutex<Option<Child>>> = OnceLock::new();

    fn child_slot() -> &'static Mutex<Option<Child>> {
        CHILD_PROC.get_or_init(|| Mutex::new(None))
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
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
            let l_auto = to_wide("Windows 起動時に自動起動");
            let l_exit = to_wide("安全終了");

            AppendMenuW(hmenu, MF_STRING, IDM_OPEN_UI, l_open.as_ptr());
            AppendMenuW(hmenu, MF_STRING, IDM_UNLOAD_ALL, l_unload.as_ptr());
            AppendMenuW(hmenu, MF_STRING, IDM_RESTART, l_restart.as_ptr());
            AppendMenuW(hmenu, MF_SEPARATOR, 0, ptr::null());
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
                    IDM_AUTOSTART => {
                        let cur = is_autostart_enabled();
                        set_autostart_enabled(!cur);
                    }
                    IDM_EXIT => {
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
        let mutex_name = to_wide("Local\\TsukuyomiTsukigasaLlmSupervisorTray");
        let h_mutex = unsafe { CreateMutexW(ptr::null_mut(), 1, mutex_name.as_ptr()) };
        if !h_mutex.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(h_mutex);
            }
            open_url_in_browser(UI_URL);
            return;
        }

        if !start_supervisor_process() {
            if !h_mutex.is_null() {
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
            if !h_mutex.is_null() {
                unsafe {
                    CloseHandle(h_mutex);
                }
            }
            return;
        }

        let mut tip_buf = [0u16; 128];
        let tip_text = to_wide("Tsukigasa LLM Supervisor (ダブルクリックでUIを開く)");
        let copy_len = tip_text.len().min(tip_buf.len());
        tip_buf[..copy_len].copy_from_slice(&tip_text[..copy_len]);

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
            Shell_NotifyIconW(NIM_DELETE, &mut nid);
            if !h_mutex.is_null() {
                CloseHandle(h_mutex);
            }
        }
    }
}

#[cfg(windows)]
fn main() {
    win_tray::run();
}
