//! Windows 共通通知モジュール（タスクトレイ版・CLI 本体で同一実装を共有）
//!
//! 外部クレート依存ゼロ（純 `std` + Win32 FFI のみ）で、
//! `Shell_NotifyIconW`（`NIF_INFO` + `NIIF_WARNING` / `NIIF_ERROR`）通知を提供する。

#[cfg(windows)]
pub mod imp {
    use std::collections::VecDeque;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    pub const TRAY_MUTEX_NAME: &str = "Local\\TsukuyomiTsukigasaLlmSupervisorTray";

    pub const WM_DESTROY: u32 = 0x0002;
    pub const WM_CLOSE: u32 = 0x0010;
    pub const WM_USER: u32 = 0x0400;
    pub const WM_TRAYICON: u32 = WM_USER + 1;
    pub const WM_ALERT_NOTIFY: u32 = WM_USER + 2;

    pub const NIF_MESSAGE: u32 = 0x0000_0001;
    pub const NIF_ICON: u32 = 0x0000_0002;
    pub const NIF_TIP: u32 = 0x0000_0004;
    pub const NIF_INFO: u32 = 0x0000_0010;
    pub const NIM_ADD: u32 = 0x0000_0000;
    pub const NIM_MODIFY: u32 = 0x0000_0001;
    pub const NIM_DELETE: u32 = 0x0000_0002;
    pub const NIIF_WARNING: u32 = 0x0000_0002;
    pub const NIIF_ERROR: u32 = 0x0000_0003;

    pub const IDI_APPLICATION: usize = 32512;
    const IMAGE_ICON: u32 = 1;
    const LR_LOADFROMFILE: u32 = 0x0010;
    const LR_DEFAULTSIZE: u32 = 0x0040;
    const SYNCHRONIZE: u32 = 0x0010_0000;

    /// バイナリへ埋め込んだ月暈アイコン（マルチサイズ ICO）
    const APP_ICON_ICO_BYTES: &[u8] = include_bytes!("../assets/tsukigasa.ico");
    static CACHED_APP_ICON: OnceLock<usize> = OnceLock::new();

    pub type Hwnd = *mut c_void;
    pub type Hinstance = *mut c_void;
    pub type Hicon = *mut c_void;
    pub type Hmenu = *mut c_void;
    #[allow(dead_code)]
    pub type Handle = *mut c_void;

    #[repr(C)]
    pub struct Point {
        pub x: i32,
        pub y: i32,
    }

    #[repr(C)]
    pub struct Msg {
        pub hwnd: Hwnd,
        pub message: u32,
        pub w_param: usize,
        pub l_param: isize,
        pub time: u32,
        pub pt: Point,
        pub l_private: u32,
    }

    #[repr(C)]
    pub struct WndClassW {
        pub style: u32,
        pub lpfn_wnd_proc: unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize,
        pub cb_cls_extra: i32,
        pub cb_wnd_extra: i32,
        pub h_instance: Hinstance,
        pub h_icon: Hicon,
        pub h_cursor: *mut c_void,
        pub hbr_background: *mut c_void,
        pub lpsz_menu_name: *const u16,
        pub lpsz_class_name: *const u16,
    }

    #[repr(C)]
    pub struct NotifyIconDataW {
        pub cb_size: u32,
        pub h_wnd: Hwnd,
        pub u_id: u32,
        pub u_flags: u32,
        pub u_callback_message: u32,
        pub h_icon: Hicon,
        pub sz_tip: [u16; 128],
        pub dw_state: u32,
        pub dw_state_mask: u32,
        pub sz_info: [u16; 256],
        pub u_timeout_or_version: u32,
        pub sz_info_title: [u16; 64],
        pub dw_info_flags: u32,
        pub guid_item: [u8; 16],
        pub h_balloon_icon: Hicon,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
        fn OpenMutexW(dw_desired_access: u32, b_inherit_handle: i32, lp_name: *const u16) -> isize;
        fn CloseHandle(h_object: isize) -> i32;
        fn GetLastError() -> u32;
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
        fn LoadImageW(
            h_inst: Hinstance,
            name: *const u16,
            img_type: u32,
            cx: i32,
            cy: i32,
            fu_load: u32,
        ) -> Handle;
    }

    #[link(name = "shell32")]
    extern "system" {
        pub fn Shell_NotifyIconW(dw_message: u32, lp_data: *mut NotifyIconDataW) -> i32;
    }

    /// 文字列をヌル終端 UTF-16 へ変換する
    pub fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// UTF-16 固定長バッファへサロゲートペア境界を壊さずヌル終端付きでコピーする
    pub fn copy_wide_truncated(buf: &mut [u16], s: &str) {
        buf.fill(0);
        if buf.is_empty() {
            return;
        }
        let max_units = buf.len() - 1;
        let mut written = 0usize;
        for ch in s.chars() {
            let need = ch.len_utf16();
            if written + need > max_units {
                break;
            }
            let mut tmp = [0u16; 2];
            let encoded = ch.encode_utf16(&mut tmp);
            buf[written..written + encoded.len()].copy_from_slice(encoded);
            written += encoded.len();
        }
    }

    /// タスクトレイ版（`tsukigasa-llm-supervisor-tray.exe`）が稼働中か Mutex で確認する
    pub fn is_tray_running() -> bool {
        let name = to_wide(TRAY_MUTEX_NAME);
        unsafe {
            let h = OpenMutexW(SYNCHRONIZE, 0, name.as_ptr());
            if h == 0 {
                false
            } else {
                CloseHandle(h);
                true
            }
        }
    }

    /// 月暈アイコン（`assets/tsukigasa.ico`）をロードしてキャッシュする（失敗時は既定アイコンへフォールバック）
    pub fn load_app_icon() -> Hicon {
        let raw = *CACHED_APP_ICON.get_or_init(|| {
            let icon_path = std::env::temp_dir().join("tsukigasa_llm_supervisor_icon.ico");
            if std::fs::write(&icon_path, APP_ICON_ICO_BYTES).is_ok() {
                if let Some(path_str) = icon_path.to_str() {
                    let wide = to_wide(path_str);
                    let h = unsafe {
                        LoadImageW(
                            ptr::null_mut(),
                            wide.as_ptr(),
                            IMAGE_ICON,
                            0,
                            0,
                            LR_LOADFROMFILE | LR_DEFAULTSIZE,
                        )
                    };
                    if !h.is_null() {
                        return h as usize;
                    }
                }
            }
            let fallback = unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION as *const u16) };
            fallback as usize
        });
        raw as Hicon
    }

    /// 共通 Windows バルーン／トースト通知（`NIIF_WARNING` / `NIIF_ERROR` 出し分け）を表示する
    pub fn show_tray_balloon(hwnd: Hwnd, h_icon: Hicon, is_error: bool, message: &str) {
        let mut nid = NotifyIconDataW {
            cb_size: std::mem::size_of::<NotifyIconDataW>() as u32,
            h_wnd: hwnd,
            u_id: 1,
            u_flags: NIF_INFO,
            u_callback_message: WM_TRAYICON,
            h_icon,
            sz_tip: [0u16; 128],
            dw_state: 0,
            dw_state_mask: 0,
            sz_info: [0u16; 256],
            u_timeout_or_version: 5000,
            sz_info_title: [0u16; 64],
            dw_info_flags: if is_error { NIIF_ERROR } else { NIIF_WARNING },
            guid_item: [0u8; 16],
            h_balloon_icon: ptr::null_mut(),
        };
        let title = if is_error {
            "Tsukigasa エラー"
        } else {
            "Tsukigasa 警告"
        };
        copy_wide_truncated(&mut nid.sz_info_title, title);
        copy_wide_truncated(&mut nid.sz_info, message);
        unsafe {
            let ok = Shell_NotifyIconW(NIM_MODIFY, &mut nid);
            if ok == 0 {
                let err = GetLastError();
                eprintln!("[WARN] win_notify: Shell_NotifyIconW(NIM_MODIFY) failed (err={err}, is_error={is_error})");
            }
        }
    }

    #[allow(dead_code)]
    fn extract_json_u64(src: &str, key: &str) -> Option<u64> {
        let needle = format!("\"{key}\":");
        let start = src.find(&needle)? + needle.len();
        let rest = src[start..].trim_start();
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<u64>().ok()
    }

    #[allow(dead_code)]
    fn extract_json_string(src: &str, key: &str) -> Option<String> {
        let needle = format!("\"{key}\":");
        let start = src.find(&needle)? + needle.len();
        let rest = src[start..].trim_start();
        let mut chars = rest.chars();
        if chars.next()? != '"' {
            return None;
        }
        let mut out = String::new();
        let mut escaped = false;
        for ch in chars {
            if escaped {
                match ch {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => out.push(other),
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                return Some(out);
            } else {
                out.push(ch);
            }
        }
        None
    }

    /// `GET /api/alerts` の JSON 応答から `(latest_seq, Vec<(is_error, message)>)` を抽出する
    #[allow(dead_code)]
    pub fn parse_alerts_response(body: &str) -> (u64, Vec<(bool, String)>) {
        let latest = extract_json_u64(body, "latest_seq").unwrap_or(0);
        let mut out = Vec::new();
        let Some(arr_pos) = body.find("\"alerts\":[") else {
            return (latest, out);
        };
        let rest = &body[arr_pos + "\"alerts\":[".len()..];
        let mut depth = 0i32;
        let mut in_str = false;
        let mut escaped = false;
        let mut obj_start: Option<usize> = None;
        for (idx, ch) in rest.char_indices() {
            if in_str {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_str = false;
                }
                continue;
            }
            match ch {
                '"' => in_str = true,
                '{' => {
                    if depth == 0 {
                        obj_start = Some(idx);
                    }
                    depth += 1;
                }
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        if let Some(s) = obj_start.take() {
                            let obj = &rest[s..=idx];
                            let level = extract_json_string(obj, "level").unwrap_or_default();
                            if let Some(msg) = extract_json_string(obj, "message") {
                                let is_error = level == "error";
                                out.push((is_error, msg));
                            }
                        }
                    }
                }
                ']' if depth == 0 => break,
                _ => {}
            }
        }
        (latest, out)
    }

    // CLI 本体専用：非表示通知ウィンドウ＋`Shell_NotifyIconW` 監視ガード
    #[derive(Debug, Clone)]
    struct QueuedCliAlert {
        is_error: bool,
        message: String,
    }

    static CLI_ALERT_QUEUE: OnceLock<Mutex<VecDeque<QueuedCliAlert>>> = OnceLock::new();

    fn cli_alert_queue() -> &'static Mutex<VecDeque<QueuedCliAlert>> {
        CLI_ALERT_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
    }

    unsafe extern "system" fn cli_wnd_proc(
        hwnd: Hwnd,
        msg: u32,
        w_param: usize,
        l_param: isize,
    ) -> isize {
        match msg {
            WM_ALERT_NOTIFY => {
                let h_icon = load_app_icon();
                let next = cli_alert_queue().lock().ok().and_then(|mut q| q.pop_front());
                if let Some(alert) = next {
                    show_tray_balloon(hwnd, h_icon, alert.is_error, &alert.message);
                }
                0
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, w_param, l_param),
        }
    }

    /// CLI 本体の Windows 通知スレッド停止ガード（ドロップ時に `NIM_DELETE` して後始末）
    #[allow(dead_code)]
    pub struct CliNotifierGuard {
        running: Arc<AtomicBool>,
        hwnd_val: Arc<Mutex<usize>>,
    }

    impl Drop for CliNotifierGuard {
        fn drop(&mut self) {
            self.running.store(false, Ordering::Relaxed);
            if let Ok(g) = self.hwnd_val.lock() {
                if *g != 0 {
                    unsafe {
                        PostMessageW(*g as Hwnd, WM_CLOSE, 0, 0);
                    }
                }
            }
        }
    }

    /// CLI 本体向けにタスクトレイ版と同一処理の Windows 通知スレッドを起動する
    /// （タスクトレイ版が稼働中の場合は二重通知を防ぐため自動的に抑止する）
    #[allow(dead_code)]
    pub fn spawn_cli_notifier<F>(fetch_since: F) -> CliNotifierGuard
    where
        F: Fn(u64) -> (u64, Vec<(bool, String)>) + Send + 'static,
    {
        let running = Arc::new(AtomicBool::new(true));
        let hwnd_val = Arc::new(Mutex::new(0usize));

        let run_ui = Arc::clone(&running);
        let hwnd_ui = Arc::clone(&hwnd_val);
        let run_poll = Arc::clone(&running);
        let hwnd_poll = Arc::clone(&hwnd_val);

        std::thread::spawn(move || {
            let class_name = to_wide("TsukuyomiTsukigasaCliNotifyClass");
            let win_title = to_wide("Tsukigasa LLM Supervisor Notify");
            let h_instance = unsafe { GetModuleHandleW(ptr::null()) };
            let h_icon = load_app_icon();
            let wc = WndClassW {
                style: 0,
                lpfn_wnd_proc: cli_wnd_proc,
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
                return;
            }
            if let Ok(mut g) = hwnd_ui.lock() {
                *g = hwnd as usize;
            }

            let mut tip_buf = [0u16; 128];
            copy_wide_truncated(&mut tip_buf, "Tsukigasa LLM Supervisor (CLI 通知)");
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
                let ok = Shell_NotifyIconW(NIM_ADD, &mut nid);
                if ok == 0 {
                    let err = GetLastError();
                    eprintln!("[WARN] win_notify: Shell_NotifyIconW(NIM_ADD) failed (err={err})");
                }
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
                while run_ui.load(Ordering::Relaxed) && GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                Shell_NotifyIconW(NIM_DELETE, &mut nid);
            }
        });

        std::thread::spawn(move || {
            let (mut since_seq, _) = fetch_since(0);
            while run_poll.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(3));
                if !run_poll.load(Ordering::Relaxed) {
                    break;
                }
                let (latest, alerts) = fetch_since(since_seq);
                if latest > since_seq {
                    since_seq = latest;
                }
                if alerts.is_empty() || is_tray_running() {
                    // トレイ版が稼働中の場合は二重通知を抑止する
                    continue;
                }
                let target_hwnd = hwnd_poll.lock().ok().map(|g| *g).unwrap_or(0);
                if target_hwnd == 0 {
                    continue;
                }
                if let Ok(mut q) = cli_alert_queue().lock() {
                    for (is_error, message) in alerts {
                        if q.len() >= 16 {
                            q.pop_front();
                        }
                        q.push_back(QueuedCliAlert { is_error, message });
                    }
                }
                unsafe {
                    PostMessageW(target_hwnd as Hwnd, WM_ALERT_NOTIFY, 0, 0);
                }
            }
        });

        CliNotifierGuard { running, hwnd_val }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn アラートjson応答から種別と本文を抽出できること() {
            let sample = r#"{"v":1,"latest_seq":12,"alerts":[{"seq":11,"level":"warning","message":"low_entropy_warning: 反復検知"},{"seq":12,"level":"error","message":"backend_error: \"timeout\""}]}"#;
            let (latest, list) = parse_alerts_response(sample);
            assert_eq!(latest, 12);
            assert_eq!(list.len(), 2);
            assert_eq!(list[0], (false, "low_entropy_warning: 反復検知".to_string()));
            assert_eq!(list[1], (true, "backend_error: \"timeout\"".to_string()));
        }

        #[test]
        fn utf16切り詰めがサロゲートペアを壊さないこと() {
            let mut buf = [0u16; 5];
            copy_wide_truncated(&mut buf, "AB😀C");
            assert_eq!(*buf.last().unwrap(), 0);
            let len = buf.iter().position(|&c| c == 0).unwrap();
            let decoded = String::from_utf16(&buf[..len]).unwrap();
            assert_eq!(decoded, "AB😀");

            let mut buf2 = [0u16; 4];
            copy_wide_truncated(&mut buf2, "AB😀C");
            assert_eq!(*buf2.last().unwrap(), 0);
            let len2 = buf2.iter().position(|&c| c == 0).unwrap();
            let decoded2 = String::from_utf16(&buf2[..len2]).unwrap();
            assert_eq!(decoded2, "AB");
        }
    }
}
