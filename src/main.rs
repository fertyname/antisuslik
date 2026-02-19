use std::ffi::c_void;
use std::io::Cursor;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicPtr, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use image::codecs::jpeg::JpegEncoder;
use image::{ColorType, ImageEncoder};
use teloxide::prelude::*;
use teloxide::types::{ChatId, InputFile};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

static COUNT: AtomicI32 = AtomicI32::new(1);
static OVERLAY_HWND: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static HOOK: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static TEXT: OnceLock<Mutex<String>> = OnceLock::new();
static OVERLAY_VISIBLE: AtomicBool = AtomicBool::new(false);
static LAST_CHAT_ID: AtomicI64 = AtomicI64::new(0);
static BOT_TX: OnceLock<UnboundedSender<BotCmd>> = OnceLock::new();
const BOT_TOKEN: &str = "PASTE_BOT_TOKEN_HERE";
const DEFAULT_CHAT_ID: i64 = 0;
static HOTKEY_MASK: AtomicU32 = AtomicU32::new(0);
static KEY_STATE: AtomicU32 = AtomicU32::new(0);

const HK_HOME: i32 = 1;
const HK_PGUP: i32 = 2;
const HK_PGDN: i32 = 3;
const HKM_HOME: u32 = 1 << 0;
const HKM_PGUP: u32 = 1 << 1;
const HKM_PGDN: u32 = 1 << 2;
const KS_HOME: u32 = 1 << 0;
const KS_PGUP: u32 = 1 << 1;
const KS_PGDN: u32 = 1 << 2;
const TIMER_ID: usize = 1;

#[derive(Clone, Copy)]
enum BotCmd {
    Screen(usize),
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

fn text_lock() -> &'static Mutex<String> {
    TEXT.get_or_init(|| Mutex::new(String::new()))
}

fn set_overlay_text(new_text: String) {
    if let Ok(mut guard) = text_lock().lock() {
        *guard = new_text;
    }

    let hwnd = HWND(OVERLAY_HWND.load(Ordering::Relaxed));
    if !hwnd.0.is_null() {
        unsafe {
            let _ = InvalidateRect(hwnd, None, TRUE);
        }
    }
}

fn parse_command(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim_start();

    if !first.starts_with('.') && !first.starts_with('/') {
        return None;
    }

    let cmd = first[1..].split('@').next().unwrap_or("").to_lowercase();
    if cmd.is_empty() {
        return None;
    }

    Some((cmd, rest.to_string()))
}

fn send_bot_cmd(cmd: BotCmd) {
    if let Some(tx) = BOT_TX.get() {
        let _ = tx.send(cmd);
    }
}

fn toggle_overlay() {
    let new_visible = !OVERLAY_VISIBLE.load(Ordering::Relaxed);
    OVERLAY_VISIBLE.store(new_visible, Ordering::Relaxed);
    let hwnd = HWND(OVERLAY_HWND.load(Ordering::Relaxed));
    if !hwnd.0.is_null() {
        unsafe {
            let _ = ShowWindow(hwnd, if new_visible { SW_SHOW } else { SW_HIDE });
            if new_visible {
                let _ = UpdateWindow(hwnd);
            }
        }
    }
}

fn bump_count() {
    COUNT.fetch_add(1, Ordering::Relaxed);
    let hwnd = HWND(OVERLAY_HWND.load(Ordering::Relaxed));
    if !hwnd.0.is_null() {
        unsafe {
            let _ = InvalidateRect(hwnd, None, TRUE);
        }
    }
}

fn key_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { (GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000) != 0 }
}

fn poll_keys() {
    let mut state = KEY_STATE.load(Ordering::Relaxed);

    let home_down = key_down(VK_HOME) || key_down(VK_NUMPAD7) || key_down(VK_F9);
    let pgup_down = key_down(VK_PRIOR) || key_down(VK_NUMPAD9) || key_down(VK_F8);
    let pgdn_down = key_down(VK_NEXT) || key_down(VK_NUMPAD3) || key_down(VK_F10);

    if home_down && (state & KS_HOME == 0) {
        send_bot_cmd(BotCmd::Screen(0));
    }
    if pgup_down && (state & KS_PGUP == 0) {
        toggle_overlay();
    }
    if pgdn_down && (state & KS_PGDN == 0) {
        bump_count();
    }

    if home_down {
        state |= KS_HOME;
    } else {
        state &= !KS_HOME;
    }
    if pgup_down {
        state |= KS_PGUP;
    } else {
        state &= !KS_PGUP;
    }
    if pgdn_down {
        state |= KS_PGDN;
    } else {
        state &= !KS_PGDN;
    }

    KEY_STATE.store(state, Ordering::Relaxed);
}

fn register_hotkeys(hwnd: HWND) {
    unsafe {
        if RegisterHotKey(hwnd, HK_HOME, MOD_NOREPEAT, VK_HOME.0 as u32).is_ok() {
            HOTKEY_MASK.fetch_or(HKM_HOME, Ordering::Relaxed);
        }
        if RegisterHotKey(hwnd, HK_PGUP, MOD_NOREPEAT, VK_PRIOR.0 as u32).is_ok() {
            HOTKEY_MASK.fetch_or(HKM_PGUP, Ordering::Relaxed);
        }
        if RegisterHotKey(hwnd, HK_PGDN, MOD_NOREPEAT, VK_NEXT.0 as u32).is_ok() {
            HOTKEY_MASK.fetch_or(HKM_PGDN, Ordering::Relaxed);
        }
    }
}

fn unregister_hotkeys(hwnd: HWND) {
    let mask = HOTKEY_MASK.load(Ordering::Relaxed);
    unsafe {
        if mask & HKM_HOME != 0 {
            let _ = UnregisterHotKey(hwnd, HK_HOME);
        }
        if mask & HKM_PGUP != 0 {
            let _ = UnregisterHotKey(hwnd, HK_PGUP);
        }
        if mask & HKM_PGDN != 0 {
            let _ = UnregisterHotKey(hwnd, HK_PGDN);
        }
    }
    HOTKEY_MASK.store(0, Ordering::Relaxed);
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe extern "system" fn enum_monitor_proc(
    _hmon: HMONITOR,
    _hdc: HDC,
    lprect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let rects = &mut *(lparam.0 as *mut Vec<RECT>);
    rects.push(*lprect);
    TRUE
}

fn list_monitors() -> Vec<RECT> {
    let mut rects = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_proc),
            LPARAM(&mut rects as *mut _ as isize),
        );
    }
    rects
}

fn capture_screen_jpeg(screen_index: usize) -> Result<Vec<u8>, String> {
    let rects = list_monitors();
    if rects.is_empty() {
        return Err("Нет доступных экранов".to_string());
    }
    if screen_index >= rects.len() {
        return Err(format!(
            "Экран {} не найден. Доступно: {}",
            screen_index + 1,
            rects.len()
        ));
    }

    let rect = rects[screen_index];
    let width = (rect.right - rect.left).max(1) as i32;
    let height = (rect.bottom - rect.top).max(1) as i32;

    let screen_dc = unsafe { GetDC(HWND(0 as *mut _)) };
    if screen_dc.0.is_null() {
        return Err("GetDC failed".to_string());
    }

    let mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
    if mem_dc.0.is_null() {
        unsafe { let _ = ReleaseDC(HWND(0 as *mut _), screen_dc); }
        return Err("CreateCompatibleDC failed".to_string());
    }

    let bmp = unsafe { CreateCompatibleBitmap(screen_dc, width, height) };
    if bmp.0.is_null() {
        unsafe {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(HWND(0 as *mut _), screen_dc);
        }
        return Err("CreateCompatibleBitmap failed".to_string());
    }

    let old = unsafe { SelectObject(mem_dc, bmp) };
    let ok = unsafe {
        BitBlt(
            mem_dc,
            0,
            0,
            width,
            height,
            screen_dc,
            rect.left,
            rect.top,
            SRCCOPY,
        )
    };
    if ok.is_err() {
        unsafe {
            let _ = SelectObject(mem_dc, old);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(HWND(0 as *mut _), screen_dc);
        }
        return Err("BitBlt failed".to_string());
    }

    let mut buffer = vec![0u8; (width * height * 4) as usize];
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let lines = unsafe {
        GetDIBits(
            mem_dc,
            bmp,
            0,
            height as u32,
            Some(buffer.as_mut_ptr() as *mut c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };

    unsafe {
        let _ = SelectObject(mem_dc, old);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND(0 as *mut _), screen_dc);
    }

    if lines == 0 {
        return Err("GetDIBits failed".to_string());
    }

    let mut rgb = Vec::with_capacity((width * height * 3) as usize);
    for px in buffer.chunks_exact(4) {
        rgb.push(px[2]);
        rgb.push(px[1]);
        rgb.push(px[0]);
    }

    let mut out = Vec::new();
    let mut cursor = Cursor::new(&mut out);
    let mut encoder = JpegEncoder::new_with_quality(&mut cursor, 80);
    encoder
        .write_image(&rgb, width as u32, height as u32, ColorType::Rgb8.into())
        .map_err(|e| e.to_string())?;

    Ok(out)
}

async fn send_screen(bot: Bot, chat_id: ChatId, idx: usize) {
    let res = tokio::task::spawn_blocking(move || capture_screen_jpeg(idx)).await;
    match res {
        Ok(Ok(png)) => {
            if let Ok(chat) = bot.get_chat(chat_id).await {
                eprintln!("send_screen: chat_id={} type={:?}", chat.id, chat.kind);
            } else {
                eprintln!("send_screen: chat_id={} (get_chat failed)", chat_id.0);
            }

            match bot.send_photo(chat_id, InputFile::memory(png.clone())).await {
                Ok(_) => {}
                Err(e) => {
                    eprintln!("send_photo error: {e:?}");
                    match bot.send_document(chat_id, InputFile::memory(png)).await {
                        Ok(_) => {}
                        Err(e2) => {
                            eprintln!("send_document error: {e2:?}");
                            let _ = bot
                                .send_message(
                                    chat_id,
                                    format!("Ошибка отправки фото: {e}; документ: {e2}"),
                                )
                                .await;
                        }
                    }
                }
            }
        }
        Ok(Err(e)) => {
            let _ = bot.send_message(chat_id, format!("Ошибка захвата: {e}")).await;
        }
        Err(e) => {
            let _ = bot.send_message(chat_id, format!("Ошибка захвата: {e}")).await;
        }
    }
}

fn start_bot() {
    let token = BOT_TOKEN.trim();
    if token.is_empty() || token == "PASTE_BOT_TOKEN_HERE" {
        eprintln!("BOT_TOKEN не задан, бот отключен");
        return;
    }

    let (tx, mut rx) = unbounded_channel::<BotCmd>();
    let _ = BOT_TX.set(tx);

    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build tokio runtime");

        rt.block_on(async move {
            let bot = Bot::new(token.to_string());

            let bot_for_cmds = bot.clone();
            tokio::spawn(async move {
                while let Some(cmd) = rx.recv().await {
                    let mut chat_id = LAST_CHAT_ID.load(Ordering::Relaxed);
                    if chat_id == 0 {
                        chat_id = DEFAULT_CHAT_ID;
                    }
                    if chat_id == 0 {
                        continue;
                    }
                    match cmd {
                        BotCmd::Screen(idx) => {
                            send_screen(bot_for_cmds.clone(), ChatId(chat_id), idx).await;
                        }
                    }
                }
            });

            teloxide::repl(bot, |bot: Bot, msg: Message| async move {
                if let Some(text) = msg.text() {
                    LAST_CHAT_ID.store(msg.chat.id.0, Ordering::Relaxed);

                    if let Some((cmd, rest)) = parse_command(text) {
                        if cmd == "text" {
                            let new_text = rest.trim_start().to_string();
                            set_overlay_text(new_text);
                            bot.send_message(msg.chat.id, "OK").await?;
                        } else if cmd == "chatid" {
                            bot.send_message(msg.chat.id, format!("chat id: {}", msg.chat.id.0))
                                .await?;
                        } else if cmd == "screen" {
                            let arg = rest.trim();
                            if arg.is_empty() {
                                bot.send_message(msg.chat.id, "Используй: .screen 1").await?;
                                return respond(());
                            }

                            let idx = match arg.parse::<usize>() {
                                Ok(n) if n > 0 => n - 1,
                                _ => {
                                    bot.send_message(msg.chat.id, "Нужно: .screen 1 или .screen 2")
                                        .await?;
                                    return respond(());
                                }
                            };

                            send_screen(bot.clone(), msg.chat.id, idx).await;
                        }
                    }
                }

                respond(())
            })
            .await;
        });
    });
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code != HC_ACTION as i32 {
        return CallNextHookEx(HHOOK(HOOK.load(Ordering::Relaxed)), code, wparam, lparam);
    }

    let msg = wparam.0 as u32;
    let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
    let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
    if !is_down && !is_up {
        return CallNextHookEx(HHOOK(HOOK.load(Ordering::Relaxed)), code, wparam, lparam);
    }

    let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
    let vk = kb.vkCode as u16;
    let sc = kb.scanCode;

    let is_home = vk == VK_HOME.0 || vk == VK_NUMPAD7.0 || sc == 0x47 || vk == VK_F9.0;
    let is_pgup = vk == VK_PRIOR.0 || vk == VK_NUMPAD9.0 || sc == 0x49 || vk == VK_F8.0;
    let is_pgdn = vk == VK_NEXT.0 || vk == VK_NUMPAD3.0 || sc == 0x51 || vk == VK_F10.0;

    let mask = HOTKEY_MASK.load(Ordering::Relaxed);
    if (is_home && (mask & HKM_HOME != 0))
        || (is_pgup && (mask & HKM_PGUP != 0))
        || (is_pgdn && (mask & HKM_PGDN != 0))
    {
        return CallNextHookEx(HHOOK(HOOK.load(Ordering::Relaxed)), code, wparam, lparam);
    }

    if is_home {
        if is_down {
            send_bot_cmd(BotCmd::Screen(0));
            KEY_STATE.fetch_or(KS_HOME, Ordering::Relaxed);
        }
        return LRESULT(1);
    }

    if is_pgup {
        if is_down {
            toggle_overlay();
            KEY_STATE.fetch_or(KS_PGUP, Ordering::Relaxed);
        }
        return LRESULT(1);
    }

    if is_pgdn {
        if is_down {
            bump_count();
            KEY_STATE.fetch_or(KS_PGDN, Ordering::Relaxed);
        }
        return LRESULT(1);
    }

    CallNextHookEx(HHOOK(HOOK.load(Ordering::Relaxed)), code, wparam, lparam)
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            let _ = SetTimer(hwnd, TIMER_ID, 30, None);

            LRESULT(0)
        }
        WM_HOTKEY => {
            match wparam.0 as i32 {
                HK_HOME => {
                    send_bot_cmd(BotCmd::Screen(0));
                    KEY_STATE.fetch_or(KS_HOME, Ordering::Relaxed);
                }
                HK_PGUP => {
                    toggle_overlay();
                    KEY_STATE.fetch_or(KS_PGUP, Ordering::Relaxed);
                }
                HK_PGDN => {
                    bump_count();
                    KEY_STATE.fetch_or(KS_PGDN, Ordering::Relaxed);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_ID {
                poll_keys();
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);

            let bg = CreateSolidBrush(rgb(255, 0, 255));
            FillRect(hdc, &ps.rcPaint, bg);
            let _ = DeleteObject(bg);

            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(hdc, rgb(255, 255, 255));

            let pitch_and_family = (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32;
            let font = CreateFontW(
                -48, 0, 0, 0, FW_BOLD.0 as i32,
                0, 0, 0,
                DEFAULT_CHARSET.0 as u32,
                OUT_DEFAULT_PRECIS.0 as u32,
                CLIP_DEFAULT_PRECIS.0 as u32,
                DEFAULT_QUALITY.0 as u32,
                pitch_and_family,
                w!("Segoe UI"),
            );
            let old = SelectObject(hdc, font);

            let text = {
                let guard = text_lock()
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                if guard.is_empty() {
                    COUNT.load(Ordering::Relaxed).to_string()
                } else {
                    guard
                }
            };
            let utf16: Vec<u16> = text.encode_utf16().collect();
            let _ = TextOutW(hdc, 20, 20, &utf16);

            SelectObject(hdc, old);
            let _ = DeleteObject(font);

            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = KillTimer(hwnd, TIMER_ID);
            unregister_hotkeys(hwnd);
            let hook = HHOOK(HOOK.swap(std::ptr::null_mut(), Ordering::Relaxed));
            if !hook.0.is_null() {
                let _ = UnhookWindowsHookEx(hook);
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn main() {
    unsafe {
        let hmodule = GetModuleHandleW(None).expect("GetModuleHandleW failed");
        let hinstance = HINSTANCE::from(hmodule);
        let class = w!("OverlayWnd");

        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            class,
            w!(""),
            WS_POPUP,
            100, 100, 220, 100,
            None, None, hinstance, None,
        )
        .expect("CreateWindowExW failed");

        OVERLAY_HWND.store(hwnd.0, Ordering::Relaxed);

        register_hotkeys(hwnd);

        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), hinstance, 0)
            .expect("SetWindowsHookExW failed");
        HOOK.store(hook.0, Ordering::Relaxed);

        start_bot();

        let _ = SetLayeredWindowAttributes(hwnd, rgb(255, 0, 255), 255, LWA_COLORKEY);

        let visible = OVERLAY_VISIBLE.load(Ordering::Relaxed);
        let _ = ShowWindow(hwnd, if visible { SW_SHOW } else { SW_HIDE });
        if visible {
            let _ = UpdateWindow(hwnd);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
