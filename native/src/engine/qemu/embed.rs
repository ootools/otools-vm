//! 把 QEMU 的显示窗口「贴」进宿主面板（Windows）。
//!
//! 与 macOS 侧 `vz/view.rs` 是同一套思路，但机制完全不同：
//!
//! - macOS 有 `VZVirtualMachineView`，是可以直接 `addSubview` 的**原生视图**；
//! - Windows 上 QEMU 只会开一个**自己的顶层窗口**，我们拿不到任何视图对象。
//!
//! ## 为什么不是 SetParent，而是「属主弹窗悬浮层」
//!
//! 最早用 `SetParent` 把 QEMU 窗口挂成宿主的子窗口，实测**死路一条**：
//! 宿主整个客户区是 WebView2 的 DirectComposition 内容，hwnd 子窗口在合成时
//! 被压在下面（经典 airspace 问题）——子窗口 z 序第一、可见、SDL 确实在画，
//! 屏幕上就是看不见（用户视角：控制台区域恒黑）。
//!
//! 所以改成**属主弹窗（owned popup）悬浮层**：QEMU 窗口保持顶层窗口，
//! 剥掉标题栏，`GWLP_HWNDPARENT` 设为宿主窗口。属主弹窗天然：
//!
//! - 恒在属主（宿主）之上——盖得住 WebView2；
//! - 跟随属主最小化/还原/置后——切别的应用它不乱飘；
//! - 不占任务栏图标、不抢 Alt+Tab。
//!
//! 画面仍由 SDL 直接画进 QEMU 窗口，**不经过我们转发像素**——这是选它而不是
//! VNC 的全部理由：没有一次额外的拷贝与编码。
//!
//! 代价是要自己维持「贴合」：宿主移动/缩放时把悬浮层挪过去。靠前端的
//! `update_rect`（布局变化）+ 看门狗里的宿主 `LOCATIONCHANGE` 钩子（窗口拖动）。
//!
//! ## 为什么必须能找到「哪个窗口是 QEMU 的」
//!
//! QEMU 不告诉我们它的窗口句柄，只能反查：用**子进程 PID** 匹配顶层窗口
//! （`GetWindowThreadProcessId`）。这条路径比「按标题匹配」可靠——标题是
//! 我们自己传的 `-name`，用户改个名字就失配。
//!
//! ## 已知限制（都是有意的取舍）
//!
//! - 需要 QEMU 用能开窗的显示后端（`sdl`），不能用 `egl-headless`：
//!   后者根本不建窗口，没有 HWND 可用。
//! - 因此 GL 与「内嵌」在 Windows 上**暂不能同时满足**。
//!   想要 GL 就得用 `egl-headless` + 自己取帧（VNC/SPICE），那是另一条路。
//!   这个取舍写在这里，避免下一个人误以为漏做了。
//! - 悬浮层与宿主是两个窗口，拖宿主窗口时悬浮层的跟随有一个事件延迟
//!   （毫秒级，肉眼可见的「粘滞」在可接受范围）。

#![cfg(target_os = "windows")]

use std::io::Write;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EnumChildWindows, EnumWindows, GetMessageW, GetParent,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsWindow, KillTimer,
    MoveWindow, SetParent, SetTimer, SetWindowLongPtrW, ShowWindow, TranslateMessage,
    EVENT_OBJECT_CREATE, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW, GWLP_HWNDPARENT,
    GWL_STYLE, MSG, OBJID_WINDOW, SW_HIDE, SW_SHOW, WINEVENT_OUTOFCONTEXT, WM_TIMER, WS_CAPTION,
    WS_CHILD, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME, WS_VISIBLE,
};

use super::super::ViewRect;

/// 把内嵌过程的关键节点追加到 `~/.otools/local/vm/embed.log`。
///
/// 插件是 cdylib，`eprintln!` 落到宿主 stderr，界面上看不见；而「窗口到底
/// 挂没挂上」这类问题只能靠现场证据定位，光靠猜会反复打转（实测踩过：
/// 顶层枚举看不到窗口，既可能是没窗口、也可能是已经被挂成了子窗口）。
/// 所以落文件，事后随时可读。写失败一律忽略——诊断不能影响功能。
pub(crate) fn trace(line: &str) {
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(crate::paths::vm_root_dir().join("embed.log"))
    else {
        return;
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs())
        .unwrap_or(0);
    let _ = writeln!(file, "[{}] {}", stamp, line);
}

/// 描述一个窗口（pid + 标题），只用于日志。
fn describe(hwnd: HWND) -> String {
    if hwnd.is_null() {
        return "null".to_string();
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    let mut buf = [0u16; 256];
    let title = unsafe {
        let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        }
    };
    format!("hwnd={:?} pid={} title={:?}", hwnd, pid, title)
}

/// 一个已贴上的悬浮层窗口。
struct Embedded {
    child: HWND,
    /// 被贴附的 QEMU 进程 pid，用于在重贴时判断是否是同一台机器。
    pid: u32,
    /// 属主（宿主）窗口：悬浮层跟随它，重摆位置时要拿它换算屏幕坐标。
    host: HWND,
}

// HWND 是个裸指针包装，跨线程传递由我们自己保证：所有操作都在持有
// `EMBEDDED` 锁的前提下进行，且只在需要时短暂进入。
unsafe impl Send for Embedded {}

static EMBEDDED: Mutex<Option<Embedded>> = Mutex::new(None);

/// 最近一次前端上报的矩形。
///
/// 看门狗重新挂窗口时要按它摆位置，所以得留一份；`update_view_rect` 会持续更新。
static LAST_RECT: Mutex<Option<ViewRect>> = Mutex::new(None);

/// 宿主窗口 HWND。
///
/// 插件跑在宿主进程里但拿不到 Tauri 的 Window 句柄，所以反查：
/// 枚举顶层窗口，找**可见、有标题、面积最大**的那个。
/// Wry/WebView2 的窗口类在 tauri 里是 `Tauri Window`，但不同版本可能变，
/// 因此不用类名匹配，改用「面积最大」——不依赖 Tauri 的内部命名。
///
/// **「面积最大的可见窗口」这个启发式是错的，别再用它当首选。**
///
/// 实测踩过：桌面本身（`Program Manager`，explorer 的窗口）永远「可见、有标题、
/// 且铺满整屏」，于是它总是面积最大的那个。把它当成宿主后 `SetParent` 会
/// **成功**——可挂到桌面上等于没挂，画面依旧是独立浮窗，而且不报错，
/// 极难定位（正是靠 embed.log 才抓到）。
///
/// 正确判据：插件是宿主进程里的 cdylib，**宿主窗口必然属于当前进程**。
/// 所以先只在本进程（`current_pid()`）的窗口里挑最大的，桌面和其它应用的
/// 窗口天然被排除。挑不到才退回全局最大，并显式跳过桌面/任务栏这类外壳窗口。
///
/// 另外必须排除虚拟机自己的窗口：QEMU 的 SDL 窗口同样「可见、有标题」，
/// 而且常常比宿主窗口还大，被当成宿主会导致 `SetParent(qemu, qemu)` 自挂失败。
fn host_hwnd(exclude_pid: u32, exclude_hwnd: HWND) -> Option<HWND> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowTextLengthW, IsWindowVisible,
    };

    struct Search {
        self_pid: u32,
        exclude_pid: u32,
        exclude_hwnd: HWND,
        /// 本进程（宿主）的窗口里最大的那个 —— 首选。
        owned: Option<(HWND, i64)>,
        /// 兜底：其它进程窗口里最大的那个。
        fallback: Option<(HWND, i64)>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: isize) -> i32 {
        let state = &mut *(lparam as *mut Search);
        // 虚拟机自己的窗口（以及同进程的其它 QEMU 辅助窗口）都不能当宿主。
        if hwnd == state.exclude_hwnd {
            return 1;
        }
        let mut owner: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut owner);
        if owner == state.exclude_pid {
            return 1;
        }
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        // 没有标题的多半是内部辅助窗口（IME、托盘等），跳过。
        if GetWindowTextLengthW(hwnd) == 0 {
            return 1;
        }
        // 跳过桌面与任务栏这类外壳窗口：它们铺满整屏，会把「最大」抢走。
        let mut class = [0u16; 256];
        let len = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
        let class = if len > 0 {
            String::from_utf16_lossy(&class[..len as usize])
        } else {
            String::new()
        };
        if class.eq_ignore_ascii_case("Progman")
            || class.eq_ignore_ascii_case("Shell_TrayWnd")
            || class.eq_ignore_ascii_case("Shell_SecondaryTrayWnd")
        {
            return 1;
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return 1;
        }
        let area = ((rect.right - rect.left) as i64) * ((rect.bottom - rect.top) as i64);
        if owner == state.self_pid {
            if state.owned.map(|(_, best)| area > best).unwrap_or(true) {
                state.owned = Some((hwnd, area));
            }
        } else if state.fallback.map(|(_, best)| area > best).unwrap_or(true) {
            state.fallback = Some((hwnd, area));
        }
        1
    }

    let self_pid = current_pid();
    let mut state = Search {
        self_pid,
        exclude_pid,
        exclude_hwnd,
        owned: None,
        fallback: None,
    };
    unsafe {
        EnumWindows(Some(callback), &mut state as *mut Search as isize);
    }
    let picked = state.owned.or(state.fallback);
    match picked {
        Some((hwnd, _)) => {
            trace(&format!(
                "host_hwnd: 选中 {}（本进程窗口={}, 当前进程 pid={}）",
                describe(hwnd),
                state.owned.is_some(),
                self_pid
            ));
            Some(hwnd)
        }
        None => {
            trace("host_hwnd: 一个候选都没找到");
            None
        }
    }
}

/// 找出属于指定进程的顶层窗口。
///
/// QEMU 起窗有延迟：进程启动后要等它初始化显示后端才创建窗口，所以这里带重试。
/// 不重试会稳定地拿不到句柄——而报错「找不到窗口」会让用户以为是环境问题。
///
/// **不过滤可见性**：`hide_until_attached` 会抢先把窗口藏起来（避免启动时
/// 闪一下），若这里要求 `IsWindowVisible`，隐藏之后 attach 就永远找不到它。
/// 「可见」是我们要改变的状态，不能拿来当筛选条件。
fn find_window_of_process(pid: u32, timeout_ms: u64) -> Option<HWND> {
    use windows_sys::Win32::UI::WindowsAndMessaging::EnumWindows;

    struct Search {
        pid: u32,
        found: Option<(HWND, i32)>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: isize) -> i32 {
        let state = &mut *(lparam as *mut Search);
        let mut owner: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut owner);
        if owner != state.pid {
            return 1;
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return 1;
        }
        let area = (rect.right - rect.left).max(0) * (rect.bottom - rect.top).max(0);
        // 隐藏窗口的 GetWindowRect 仍能返回原尺寸，只是面积可能为 0。
        // 用「有尺寸」而不是「可见」来排除 SDL 的辅助空窗口。
        if area <= 0 {
            return 1;
        }
        // SDL 可能建不止一个窗口，取面积最大的那个。
        if state.found.map(|(_, best)| area > best).unwrap_or(true) {
            state.found = Some((hwnd, area));
        }
        1
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        let mut state = Search {
            pid,
            found: None,
        };
        unsafe {
            EnumWindows(Some(callback), &mut state as *mut Search as isize);
        }
        if let Some((hwnd, _)) = state.found {
            return Some(hwnd);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
    }
}

/// 当前进程（宿主）的 pid。
///
/// 插件跑在宿主进程里，而 QEMU 是它的**子进程**——两者 pid 必然不同。
/// 按标题兜底找窗口时必须排除宿主自己的窗口：宿主界面标题里常常就带着
/// 虚拟机名字（打开某台机器的控制台时更是如此），不排除就会把 OTools 自己
/// 的窗口当成虚拟机窗口挂上去（表现为整个宿主界面被塞进那块面板里）。
fn current_pid() -> u32 {
    std::process::id()
}

/// 按窗口标题兜底找 QEMU 的显示窗口。
///
/// 只在「按 pid 找不到」时启用。`build_args` 给 QEMU 传了 `-name <虚拟机名>`，
/// 所以窗口标题里带着虚拟机名——即使窗口不属于我们记录的 pid（例如 QEMU 把
/// 显示窗口建在了子进程里），也能按标题把它认出来。
///
/// 与 `find_window_of_process` 一样带重试，且用「有尺寸」而不是「可见」筛选，
/// 以免被 `hide_until_attached` 藏起来之后就再也找不到。
fn find_window_by_title(name: &str, timeout_ms: u64) -> Option<HWND> {
    use windows_sys::Win32::UI::WindowsAndMessaging::EnumWindows;

    let target = name.trim().to_ascii_lowercase();
    if target.is_empty() {
        return None;
    }
    let self_pid = current_pid();

    struct Search {
        target: String,
        self_pid: u32,
        found: Option<(HWND, i32)>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: isize) -> i32 {
        let state = &mut *(lparam as *mut Search);
        // 排除宿主进程自己的窗口（含 OTools 主窗口与它所有子窗口的顶层宿主）。
        let mut owner: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut owner);
        if owner == state.self_pid {
            return 1;
        }
        let mut title = [0u16; 512];
        let len = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        if len <= 0 {
            return 1;
        }
        let text = String::from_utf16_lossy(&title[..len as usize]).to_ascii_lowercase();
        if !text.contains(state.target.as_str()) {
            return 1;
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return 1;
        }
        let area = (rect.right - rect.left).max(0) * (rect.bottom - rect.top).max(0);
        if area <= 0 {
            return 1;
        }
        // 同名的取面积最大的那个（SDL 可能建辅助窗口）。
        if state.found.map(|(_, best)| area > best).unwrap_or(true) {
            state.found = Some((hwnd, area));
        }
        1
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        let mut state = Search {
            target: target.clone(),
            self_pid,
            found: None,
        };
        unsafe {
            EnumWindows(Some(callback), &mut state as *mut Search as isize);
        }
        if let Some((hwnd, _)) = state.found {
            return Some(hwnd);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(80));
    }
}

/// 先按 pid 找，找不到再按标题兜底。
///
/// 按 pid 匹配是首选（不受用户改名影响）；只有它失效时才动用标题兜底。
/// 兜底发生在窗口已经存在的情况下，通常第一次枚举就命中，不会额外拖长时间。
fn find_vm_window(pid: u32, name: Option<&str>, timeout_ms: u64) -> Option<HWND> {
    if let Some(hwnd) = find_window_of_process(pid, timeout_ms) {
        return Some(hwnd);
    }
    // 兜底单独给一个小预算：窗口若真存在，第一次枚举就命中（毫秒级），
    // 没必要再占满整个 timeout，否则失败路径会拖成两倍长。
    let fallback_ms = timeout_ms.min(3_000);
    name.and_then(|name| find_window_by_title(name, fallback_ms))
}

/// 挂载等待窗口：20 秒。
///
/// 8 秒对「轻 VM」够用，但对 Windows 11 + 大内存 + WHPX 这种重配置偏紧：
/// QEMU 要先建窗口再初始化设备，窗口出现得比想象中晚。等不到就报
/// 「找不到显示窗口」，而用户看到的是画面停在独立窗口里——所以宁可多等。
const ATTACH_WAIT_MS: u64 = 20_000;

/// 把 QEMU 窗口嵌进宿主面板的指定矩形。
///
/// 收 pid 而不是 `&Child`：进程的唯一持有者是调用方的 `CHILDREN` 表，
/// 这里不该再持有一份引用，否则生命周期会被两处同时管。
pub fn attach_by_pid(pid: u32, name: &str, rect: ViewRect) -> Result<(), String> {
    attach_with_timeout(pid, name, rect, ATTACH_WAIT_MS)
}

/// 实际实现。`timeout_ms` 单独提出来的唯一目的是让测试能快速失败——
/// 单测里等 8 秒的失败路径会让整个测试套变得难以忍受。
fn attach_with_timeout(
    pid: u32,
    name: &str,
    rect: ViewRect,
    timeout_ms: u64,
) -> Result<(), String> {
    if !rect.is_valid() {
        return Err("控制台区域尺寸无效，请先切到控制台再启动".to_string());
    }
    // 同一台机器重复 attach 时先摘掉旧的，避免留下孤儿子窗口。
    if let Some(existing) = embedded_pid() {
        if existing != pid {
            detach();
        }
    }
    let qemu = match find_vm_window(pid, Some(name), timeout_ms) {
        Some(hwnd) => {
            trace(&format!(
                "attach: 找到虚拟机窗口 {} (请求 pid={} name={} 等待{}ms)",
                describe(hwnd),
                pid,
                name,
                timeout_ms
            ));
            hwnd
        }
        None => {
            trace(&format!(
                "attach: 找不到虚拟机窗口 (pid={} name={} 等待{}ms)",
                pid, name, timeout_ms
            ));
            return Err(format!(
                "找不到虚拟机的显示窗口（已按 pid {} 与窗口标题「{}」双重查找，等待 {}ms）。\
                 可能原因：显示后端不建窗口（如 egl-headless），或客户机太重、窗口出现得更晚",
                pid, name, timeout_ms
            ));
        }
    };
    // 排除虚拟机自己的窗口与它所在进程的所有窗口，否则可能把 QEMU 自己
    // 当成「面积最大的宿主窗口」，SetParent 自挂必失败。
    let parent = match host_hwnd(pid, qemu) {
        Some(hwnd) => {
            trace(&format!("attach: 选中宿主窗口 {}", describe(hwnd)));
            hwnd
        }
        None => {
            trace("attach: 找不到宿主窗口（桌面上没有「可见且有标题」的顶层窗口）");
            return Err(
                "找不到宿主窗口：桌面上没有「可见且有标题」的顶层窗口，请确认 OTools 窗口已显示"
                    .to_string(),
            );
        }
    };

    // overlay_onto 是 unsafe（里面全是 Win32 调用），调用点必须显式标出来。
    unsafe { overlay_onto(qemu, parent, rect)? };
    // 只留这一块可见：SDL 可能已经建了多个窗口，叠加会把宿主界面整片盖黑。
    unsafe { hide_other_windows(pid, qemu) };

    if let Ok(mut guard) = EMBEDDED.lock() {
        *guard = Some(Embedded {
            child: qemu,
            pid,
            host: parent,
        });
    }
    if let Ok(mut guard) = LAST_RECT.lock() {
        *guard = Some(rect);
    }
    // 起看门狗：只贴一次不够。QEMU/SDL 会在客户机切显示模式时把窗口重建，
    // 新窗口是普通顶层窗口，要靠看门狗把它贴成悬浮层。
    spawn_watchdog(pid, parent as usize);
    Ok(())
}

/// 把窗口变成「盖在宿主面板上的属主弹窗」。
///
/// 为什么不 SetParent 成子窗口：宿主整个客户区是 WebView2 的
/// DirectComposition 内容，hwnd 子窗口在合成时被压在下面（airspace 问题，
/// 实测踩过：子窗口 z 序第一、可见、SDL 确实在画，屏幕上就是看不见，
/// 控制台区域恒黑）。属主弹窗是独立顶层窗口，合成不受此限制。
///
/// 属主弹窗的天然行为正好都是我们要的：恒在属主之上、跟随属主
/// 最小化/还原/置后、不占任务栏。
unsafe fn overlay_onto(child: HWND, host: HWND, rect: ViewRect) -> Result<(), String> {
    // 若之前被 SetParent 成子窗口过，先摘回顶层——属主弹窗必须是顶层窗口。
    if !GetParent(child).is_null() {
        SetParent(child, std::ptr::null_mut());
    }
    let style = GetWindowLongPtrW(child, GWL_STYLE) as u32;
    let cleaned = style
        & !(WS_CHILD
            | WS_CAPTION
            | WS_THICKFRAME
            | WS_SYSMENU
            | WS_MINIMIZEBOX
            | WS_MAXIMIZEBOX);
    SetWindowLongPtrW(
        child,
        GWL_STYLE,
        (cleaned as isize) | (WS_POPUP as isize) | (WS_VISIBLE as isize),
    );
    // 设属主 = 宿主窗口。必须在摘回顶层之后设（有父窗口时设属主不生效）。
    SetWindowLongPtrW(child, GWLP_HWNDPARENT, host as isize);
    apply_rect(child, host, rect);
    ShowWindow(child, SW_SHOW);
    Ok(())
}

/// 隐藏同一 pid 的其它顶层窗口，保证只有**一块画面**浮在宿主面板上。
///
/// 实测踩过：QEMU 的 SDL 会同时存在好几个窗口（VGA 主控台在切显示模式时
/// 反复重建、还有 serial/parallel 的 vc 控制台窗），每块都贴上去会在同一
/// 矩形上层层叠加——最上面可能是作废的 SDL 表面（全黑），把宿主界面盖死。
/// 注意：悬浮层方案里这些窗口都是**顶层窗口**，所以用 EnumWindows 而不是
/// EnumChildWindows。
unsafe fn hide_other_windows(pid: u32, keep: HWND) {
    struct Ctx {
        pid: u32,
        keep: HWND,
        hidden: u32,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: isize) -> i32 {
        let ctx = &mut *(lparam as *mut Ctx);
        if hwnd == ctx.keep {
            return 1;
        }
        let mut owner: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut owner);
        if owner != ctx.pid {
            return 1;
        }
        ShowWindow(hwnd, SW_HIDE);
        ctx.hidden += 1;
        1
    }

    let mut ctx = Ctx {
        pid,
        keep,
        hidden: 0,
    };
    EnumWindows(Some(callback), &mut ctx as *mut Ctx as isize);
    if ctx.hidden > 0 {
        trace(&format!(
            "hide_other_windows: pid={} 已隐藏 {} 个重复窗口，保留 {}",
            pid,
            ctx.hidden,
            describe(keep)
        ));
    }
}

/// 看门狗盯的 QEMU 进程 pid / 宿主窗口，供 WinEvent 回调读取。
///
/// 回调签名是系统定的、带不了自定义指针，只能走静态变量。同一时刻只有
/// 一个看门狗在跑（`WATCH_GEN` 换代即旧线程退出），所以静态单份就够。
static WATCH_PID: AtomicU32 = AtomicU32::new(0);
static WATCH_HOST: AtomicUsize = AtomicUsize::new(0);
/// 看门狗代数：每次 attach 加一。旧线程发现自己代数过期就退出，
/// 避免 detach→attach 同一台机器后两个看门狗并存、对同一窗口重复 SetParent。
static WATCH_GEN: AtomicU32 = AtomicU32::new(0);

/// WinEvent 回调（QEMU 侧）：SDL 一创建/显示新的顶层窗口，就立刻把它变成悬浮层。
///
/// 为什么用它替代纯轮询：轮询的检测延迟最长是一个周期（实测 800ms 间隔下
/// 用户能清楚看到窗口在「独立↔贴合」之间反复闪）。`SetWinEventHook` 是系统
/// 在窗口创建/显示的瞬间主动通知，out-of-context 投递延迟是毫秒级——
/// 新窗口根本来不及画出第一帧独立画面。
///
/// out-of-context 钩子的回调在**我们自己的线程**里执行（随消息泵派发），
/// 不是注入到 QEMU 线程，所以这里没有跨线程 SendMessage 的死锁风险。
unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if hwnd.is_null() || id_object != OBJID_WINDOW {
        return;
    }
    if event != EVENT_OBJECT_CREATE
        && event != EVENT_OBJECT_SHOW
        && event != EVENT_OBJECT_LOCATIONCHANGE
    {
        return;
    }
    let pid = WATCH_PID.load(Ordering::SeqCst);
    if pid == 0 || embedded_pid() != Some(pid) {
        return;
    }
    let mut owner: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut owner);
    if owner != pid {
        return;
    }
    // 事件落在当前悬浮层自己身上：SHOW 时按最新矩形摆正即可（SDL 可能挪过它）。
    let current = EMBEDDED
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|item| (item.child, item.host)));
    if let Some((child, host)) = current {
        if hwnd == child {
            if let Ok(guard) = LAST_RECT.lock() {
                if let Some(view) = *guard {
                    if event == EVENT_OBJECT_SHOW {
                        apply_rect(hwnd, host, view);
                    } else if event == EVENT_OBJECT_LOCATIONCHANGE {
                        // SDL 原地改了窗口尺寸：只有当前矩形明显偏离「期望矩形」
                        // 才重钉。我们自己的 MoveWindow 把窗口设回期望值，其
                        // LOCATIONCHANGE 偏差≈0，不会触发——避免自激死循环。
                        let mut wr: RECT = std::mem::zeroed();
                        let deviates = unsafe { GetWindowRect(hwnd, &mut wr) } != 0
                            && LAST_TARGET
                                .lock()
                                .ok()
                                .and_then(|g| *g)
                                .map(|t| {
                                    (wr.left - t.left).abs()
                                        + (wr.top - t.top).abs()
                                        + ((wr.right - wr.left) - (t.right - t.left)).abs()
                                        + ((wr.bottom - wr.top) - (t.bottom - t.top)).abs()
                                })
                                .map(|d| d > 2)
                                .unwrap_or(false);
                        if deviates {
                            apply_rect(hwnd, host, view);
                        }
                    }
                }
            }
            return;
        }
    }
    let mut rect: RECT = std::mem::zeroed();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return;
    }
    let area = (rect.right - rect.left).max(0) * (rect.bottom - rect.top).max(0);
    if area <= 0 {
        // CREATE 瞬间窗口可能还没尺寸（等 SHOW 再处理）；
        // SDL 的辅助空窗口也被这里挡掉。
        return;
    }
    let host = WATCH_HOST.load(Ordering::SeqCst) as HWND;
    if host.is_null() {
        return;
    }
    let view = match LAST_RECT.lock() {
        Ok(guard) => match *guard {
            Some(rect) => rect,
            None => return,
        },
        Err(_) => return,
    };
    // SDL 切显示模式会重建 VGA 窗口：最新的顶层窗口就是活画面，把它贴上去，
    // 旧窗口藏掉。serial/parallel 的 vc 窗口已被 `-serial none -parallel none`
    // 从源头去掉，剩下的顶层窗口都是 VGA 一脉。
    trace(&format!(
        "watchdog(hook): pid={} 出现新顶层窗口 {}，贴成悬浮层",
        pid,
        describe(hwnd)
    ));
    if overlay_onto(hwnd, host, view).is_ok() {
        hide_other_windows(pid, hwnd);
        if let Ok(mut guard) = EMBEDDED.lock() {
            *guard = Some(Embedded {
                child: hwnd,
                pid,
                host,
            });
        }
    }
}

/// WinEvent 回调（宿主侧）：宿主窗口移动/缩放时，把悬浮层跟着挪过去。
///
/// 前端的 `update_rect` 只报**视口内布局**变化；宿主窗口在桌面上被拖动时
/// 视口矩形不变，前端不会吭声——但悬浮层是屏幕绝对坐标，不跟就错位。
unsafe extern "system" fn host_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if event != EVENT_OBJECT_LOCATIONCHANGE || id_object != OBJID_WINDOW {
        return;
    }
    let host = WATCH_HOST.load(Ordering::SeqCst) as HWND;
    if hwnd != host {
        return;
    }
    let current = EMBEDDED
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|item| item.child));
    let Some(child) = current else {
        return;
    };
    if let Ok(guard) = LAST_RECT.lock() {
        if let Some(view) = *guard {
            apply_rect(child, host, view);
        }
    }
}

/// 看门狗：QEMU 侧事件钩子（贴悬浮层）+ 宿主侧位置钩子（跟随拖动），轮询兜底。
///
/// 主路径是两个 `SetWinEventHook`：
/// - QEMU 进程的 CREATE/SHOW：SDL 每次重建显示窗口（客户机切显示模式就重建，
///   OVMF 启动阶段会连续建好几个）都同步触发，毫秒级贴回——不再有可见闪烁；
/// - 宿主进程的 LOCATIONCHANGE：宿主窗口被拖动/缩放时把悬浮层跟着挪。
///
/// 钩子装不上（理论上不该发生）退回 800ms 轮询，功能仍在、只是会闪一帧。
/// 退出条件：被 detach、换贴其它机器（代数过期）、或 10 分钟上限。
/// `host` 以 `usize` 传入：`HWND` 是裸指针、不是 `Send`，不能直接 move 进
/// 线程闭包，转成整数带进去再还原即可（句柄值本身与线程无关）。
fn spawn_watchdog(pid: u32, host: usize) {
    let gen = WATCH_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    WATCH_PID.store(pid, Ordering::SeqCst);
    WATCH_HOST.store(host, Ordering::SeqCst);
    std::thread::spawn(move || {
        let host = host as HWND;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        unsafe {
            // 订阅目标进程的窗口事件（idthread=0 表示该进程所有线程）。
            // 范围从 CREATE..SHOW 扩大到含 LOCATIONCHANGE：SDL 在客户机切显示模式时
            // 既会**重建**窗口（CREATE/SHOW 已覆盖），也会**原地改尺寸**同一个窗口
            // （只发 LOCATIONCHANGE，原来的范围收不到，悬浮层就被 SDL 撑歪）。
            let hook = SetWinEventHook(
                EVENT_OBJECT_CREATE,
                EVENT_OBJECT_LOCATIONCHANGE,
                std::ptr::null_mut(),
                Some(win_event_proc),
                pid,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            if hook.is_null() {
                trace("watchdog: SetWinEventHook 安装失败，退回 800ms 轮询");
                poll_watchdog(pid, host, gen, deadline);
                return;
            }
            // 宿主位置钩子：跟随宿主窗口拖动。装不上只是拖动时不跟随，
            // 不影响主功能，所以失败不降级。
            let host_hook = SetWinEventHook(
                EVENT_OBJECT_LOCATIONCHANGE,
                EVENT_OBJECT_LOCATIONCHANGE,
                std::ptr::null_mut(),
                Some(host_event_proc),
                current_pid(),
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            trace(&format!(
                "watchdog: pid={} 事件钩子已安装（gen={}, 宿主跟随={}）",
                pid,
                gen,
                !host_hook.is_null()
            ));
            // out-of-context 钩子靠本线程的消息循环投递；WM_TIMER 既做退出
            // 检查，也顺手轮询一次兜底（钩子装晚、事件丢失等漏网情形）。
            let timer = SetTimer(std::ptr::null_mut(), 0, 800, None);
            let mut msg: MSG = std::mem::zeroed();
            loop {
                let got = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
                if got <= 0 {
                    break; // WM_QUIT 或出错
                }
                if msg.message == WM_TIMER {
                    if embedded_pid() != Some(pid)
                        || WATCH_GEN.load(Ordering::SeqCst) != gen
                        || std::time::Instant::now() >= deadline
                    {
                        break;
                    }
                    // 悬浮层方案里所有 SDL 窗口恒为顶层窗口，所以这里要先
                    // 排除「找到的就是当前悬浮层自己」——否则会每 800ms 重复贴一次。
                    if let Some(hwnd) = find_window_of_process(pid, 0) {
                        let current = EMBEDDED
                            .lock()
                            .ok()
                            .and_then(|guard| guard.as_ref().map(|item| item.child));
                        if Some(hwnd) != current {
                            trace(&format!(
                                "watchdog(poll): pid={} 漏网顶层窗口 {}，补贴",
                                pid,
                                describe(hwnd)
                            ));
                            if let Ok(guard) = LAST_RECT.lock() {
                                if let Some(view) = *guard {
                                    if overlay_onto(hwnd, host, view).is_ok() {
                                        hide_other_windows(pid, hwnd);
                                        if let Ok(mut guard) = EMBEDDED.lock() {
                                            *guard = Some(Embedded { child: hwnd, pid, host });
                                        }
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if timer != 0 {
                KillTimer(std::ptr::null_mut(), timer);
            }
            UnhookWinEvent(hook);
            if !host_hook.is_null() {
                UnhookWinEvent(host_hook);
            }
            trace(&format!("watchdog: pid={} 看门狗退出（gen={}）", pid, gen));
        }
    });
}

/// 钩子装不上时的旧式轮询兜底。
///
/// 检测延迟最长一个周期（800ms），独立窗口可能闪一下，但功能正确。
fn poll_watchdog(pid: u32, host: HWND, gen: u32, deadline: std::time::Instant) {
    let mut ticks = 0u32;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(800));
        ticks += 1;
        // 已被显式 detach，或换了新看门狗 —— 收工。
        if embedded_pid() != Some(pid) || WATCH_GEN.load(Ordering::SeqCst) != gen {
            trace(&format!(
                "watchdog: pid={} 已不再挂载，退出（第 {} 次检查）",
                pid, ticks
            ));
            return;
        }
        // 悬浮层方案里所有 SDL 窗口恒为顶层窗口，先排除「就是当前悬浮层自己」，
        // 否则每 800ms 重复贴一次。
        let Some(hwnd) = find_window_of_process(pid, 0) else {
            continue;
        };
        let current = EMBEDDED
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|item| item.child));
        if Some(hwnd) == current {
            continue;
        }
        let rect = match LAST_RECT.lock() {
            Ok(guard) => match *guard {
                Some(rect) => rect,
                None => continue,
            },
            Err(_) => continue,
        };
        trace(&format!(
            "watchdog(poll): pid={} 出现新的顶层窗口 {}，换成它做悬浮层",
            pid,
            describe(hwnd)
        ));
        if unsafe { overlay_onto(hwnd, host, rect) }.is_ok() {
            unsafe { hide_other_windows(pid, hwnd) };
            if let Ok(mut guard) = EMBEDDED.lock() {
                *guard = Some(Embedded {
                    child: hwnd,
                    pid,
                    host,
                });
            }
        }
    }
}

/// 最近一次 apply_rect 实际写给悬浮层的屏幕矩形。
///
/// 用途：看门狗在 SDL 自己改尺寸（客户机切显示模式）时把悬浮层重钉回去。
/// 但悬浮层本身是我们 MoveWindow 的，MoveWindow 又会触发它自己的
/// LOCATIONCHANGE——若不比对，就会陷入「我们移动→它报变化→我们再移动」的死循环。
/// 所以记一份「期望矩形」，只有当前窗口矩形偏离期望超过阈值才重钉，
/// 我们自己的移动恰好把窗口设成期望值，自然不会被当成「需要重钉」。
static LAST_TARGET: Mutex<Option<RECT>> = Mutex::new(None);

/// 缓存「内容区子 webview」句柄：它在一次会话里是稳定的，不必每次
/// `apply_rect`（宿主拖动会高频触发）都重新枚举子窗口。句柄失效（窗口已销毁）
/// 时 `IsWindow` 会识破并强制重枚举。HWND 是裸指针、不是 `Send`，用 `usize`
/// 存（与 `WATCH_HOST` 同思路），用的时候再转回 `HWND`。
static WEBVIEW_CHILD: Mutex<Option<usize>> = Mutex::new(None);

/// 找出「真正的插件内容区」所在的那个子 webview。
///
/// 前端 `computeRect` 报的矩形是**相对插件 webview 视口左上**的（不是相对宿主
/// 客户区原点）。但悬浮层是屏幕绝对坐标，必须换成插件内容区的屏幕原点才对。
///
/// 错位的根本来源：宿主顶层窗口的客户区原点（含原生标题栏）与插件内容区原点
/// 之间隔着标签页栏 / 工具条 / 侧栏——直接用宿主客户区原点换算，画面就整体
/// 上移、盖住头部（实测偏差约 44px，并伴随错误比例导致的尺寸漂移）。
///
/// 怎么找：枚举宿主的子窗口，挑那个**屏幕尺寸正好等于前端视口**的（视口是插件
/// webview 自己的逻辑尺寸，DPI=1 下等于设备像素）。在 Tauri 下插件确实是宿主
/// 窗口的子 webview，它的尺寸唯一对应内容区；主 webview 与其它外壳窗口尺寸不同，
/// 自动被排除。找不到时退回宿主窗口本身（降级为旧行为，不致更糟）。
fn find_webview_child(host: HWND, rect: ViewRect) -> Option<HWND> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClassNameW, IsWindowVisible};

    let scale = if rect.scale > 0.0 { rect.scale } else { 1.0 };
    let want_w = (rect.viewport_width * scale).abs();
    let want_h = (rect.viewport_height * scale).abs();

    struct Search {
        want_w: f64,
        want_h: f64,
        found: Option<(HWND, f64)>,
        fallback: Option<(HWND, i32)>,
    }

    unsafe extern "system" fn callback(hwnd: HWND, lparam: isize) -> i32 {
        let state = &mut *(lparam as *mut Search);
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut class = [0u16; 256];
        let len = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
        let class = if len > 0 {
            String::from_utf16_lossy(&class[..len as usize])
        } else {
            String::new()
        };
        // 跳过桌面 / 任务栏这类外壳窗口（理论上不会是宿主子窗口，双保险）。
        if class.eq_ignore_ascii_case("Progman")
            || class.eq_ignore_ascii_case("Shell_TrayWnd")
            || class.eq_ignore_ascii_case("Shell_SecondaryTrayWnd")
        {
            return 1;
        }
        let mut wr: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut wr) == 0 {
            return 1;
        }
        let w = (wr.right - wr.left) as f64;
        let h = (wr.bottom - wr.top) as f64;
        if w <= 0.0 || h <= 0.0 {
            return 1;
        }
        // 首选：尺寸与前端视口吻合的子窗口（= 插件内容区）。
        let diff = (w - state.want_w).abs() + (h - state.want_h).abs();
        if state.found.map(|(_, best)| diff < best).unwrap_or(true) {
            state.found = Some((hwnd, diff));
        }
        // 兜底：挑「被往下推得最多」的那个（内容区常因标签/工具条比主 webview 低）。
        let top = (wr.bottom - wr.top) as i32;
        if state.fallback.map(|(_, best)| top > best).unwrap_or(true) {
            state.fallback = Some((hwnd, top));
        }
        1
    }

    let mut state = Search {
        want_w,
        want_h,
        found: None,
        fallback: None,
    };
    unsafe {
        EnumChildWindows(host, Some(callback), &mut state as *mut Search as isize);
    }
    if let Some((hwnd, diff)) = state.found {
        // 容差：尺寸差超过 8px 视为不匹配（DPI 取整误差内都应远小于此）。
        if diff < 8.0 {
            trace(&format!(
                "find_webview_child: 命中内容区子窗口 {}（尺寸差 {:.1}）",
                describe(hwnd),
                diff
            ));
            return Some(hwnd);
        }
    }
    // 兜底：拿不到精确匹配就用被推得最深的那个子窗口。
    if let Some((hwnd, _)) = state.fallback {
        trace(&format!(
            "find_webview_child: 未精确匹配，兜底用子窗口 {}",
            describe(hwnd)
        ));
        return Some(hwnd);
    }
    trace("find_webview_child: 没找到任何子窗口，退回宿主");
    None
}

/// 按前端上报的矩形摆放悬浮层窗口（屏幕绝对坐标）。
///
/// 前端矩形相对**插件 webview 视口**（= 真实内容区）。换算 = 插件 webview 屏幕原点
/// + 矩形偏移。逻辑像素与屏幕设备像素在 DPI=1 下 1:1，DPI>1 时乘以 devicePixelRatio。
/// 最终矩形夹在插件内容区范围内，防止右/下溢出盖到宿主客户区之外。
fn apply_rect(child: HWND, host: HWND, rect: ViewRect) {
    if host.is_null() || child.is_null() {
        return;
    }
    // 内容区子 webview 在一次会话里稳定，先查缓存；失效才重新枚举。
    let cached = WEBVIEW_CHILD.lock().ok().and_then(|g| *g).map(|h| h as HWND);
    let webview = match cached {
        Some(hw) if unsafe { IsWindow(hw) } != 0 => hw,
        _ => match find_webview_child(host, rect) {
            Some(found) => {
                if let Ok(mut g) = WEBVIEW_CHILD.lock() {
                    *g = Some(found as usize);
                }
                found
            }
            // 没找到子窗口才退回宿主（降级），且**不缓存**宿主——
            // 否则会永久用错原点、把错位悄悄固化、再也不重试。
            None => host,
        },
    };

    let mut origin = POINT { x: 0, y: 0 };
    unsafe {
        ClientToScreen(webview, &mut origin);
    }
    let scale = if rect.scale > 0.0 { rect.scale } else { 1.0 };

    let x = origin.x + (rect.x * scale).round() as i32;
    let y = origin.y + (rect.y * scale).round() as i32;
    let w = ((rect.width * scale).round() as i32).max(1);
    let h = ((rect.height * scale).round() as i32).max(1);

    // 夹在插件内容区内：悬浮层是屏幕窗口，错位时容易溢出盖住宿主其它区域。
    let mut wr: RECT = unsafe { std::mem::zeroed() };
    let target = if unsafe { GetWindowRect(webview, &mut wr) } != 0 {
        let max_x = wr.left + (wr.right - wr.left);
        let max_y = wr.top + (wr.bottom - wr.top);
        let mut rx = x;
        let mut ry = y;
        let mut rw = w;
        let mut rh = h;
        if rx < wr.left {
            rw -= wr.left - rx;
            rx = wr.left;
        }
        if ry < wr.top {
            rh -= wr.top - ry;
            ry = wr.top;
        }
        if rx + rw > max_x {
            rw = (max_x - rx).max(1);
        }
        if ry + rh > max_y {
            rh = (max_y - ry).max(1);
        }
        RECT {
            left: rx,
            top: ry,
            right: rx + rw,
            bottom: ry + rh,
        }
    } else {
        RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        }
    };

    if let Ok(mut guard) = LAST_TARGET.lock() {
        *guard = Some(target);
    }
    unsafe {
        MoveWindow(
            child,
            target.left,
            target.top,
            (target.right - target.left).max(1),
            (target.bottom - target.top).max(1),
            1,
        );
    }
}

/// 抢在 attach 之前把 QEMU 的显示窗口藏起来。
///
/// QEMU 启动即建窗并弹到屏幕中央；而内嵌要等前端上报矩形。这段空窗期里
/// 用户会看到「窗口闪一下然后被吸进面板」。这里在后台等窗口出现就立刻藏掉。
///
/// **只藏不挂**：挂接要等真实的矩形，藏起来不会有副作用（attach 时会 SHOW）。
/// 超时也无需报错——真要拿不到窗口，attach 自己会给明确原因。
pub fn hide_until_attached(pid: u32, name: &str) {
    // 后台线程，不怕等：给到 30 秒。重配置的客户机窗口出现得晚，
    // 等不到就藏不住，用户会看到独立窗口闪一下停在外面。
    match find_vm_window(pid, Some(name), 30_000) {
        Some(hwnd) => {
            // 已经挂上了就别再藏（attach 可能抢先跑完）。
            if embedded_pid() == Some(pid) {
                trace(&format!("hide: pid={} 已处于挂载状态，跳过隐藏", pid));
                return;
            }
            unsafe {
                ShowWindow(hwnd, SW_HIDE);
            }
            trace(&format!("hide: pid={} name={} 已隐藏 {}", pid, name, describe(hwnd)));
        }
        None => trace(&format!(
            "hide: pid={} name={} 30s 内没找到窗口，未隐藏（画面会以独立窗口出现）",
            pid, name
        )),
    }
}

/// 按新矩形更新位置（拖动窗口、切换布局时调用）。
pub fn update_rect(rect: ViewRect) {
    // 看门狗重贴窗口时要按最新的矩形摆位置，所以顺手留一份。
    if let Ok(mut guard) = LAST_RECT.lock() {
        *guard = Some(rect);
    }
    let Ok(guard) = EMBEDDED.lock() else {
        return;
    };
    let Some(embedded) = guard.as_ref() else {
        return;
    };
    apply_rect(embedded.child, embedded.host, rect);
    // 显式忽略未使用警告式的取值：pid 在这里仅用于身份校验，见 detach。
    let _ = embedded.pid;
}

/// 收起悬浮层（前端切走控制台页时调用）。
///
/// **不销毁窗口**：那会让 QEMU 失去显示目标，客户机画面直接断掉。
/// 只是藏起来——回到控制台页 attach 时再显示。悬浮层本就是无边框的
/// 属主弹窗，「藏起来」比老方案的「还原成独立窗口」更贴用户预期：
/// 切个 TAB 不该让虚拟机画面弹到屏幕中间。
pub fn detach() {
    let Ok(mut guard) = EMBEDDED.lock() else {
        return;
    };
    let Some(embedded) = guard.take() else {
        trace("detach: 当前没有贴合中的窗口，忽略");
        return;
    };
    // 留下证据：悬浮层不见了先看这里。
    trace(&format!(
        "detach: 隐藏悬浮层 {} (pid={})",
        describe(embedded.child),
        embedded.pid
    ));
    unsafe {
        ShowWindow(embedded.child, SW_HIDE);
    }
}

/// 判断某个 pid 当前是否挂着嵌入视图（换机器时用来跳过无效的 detach）。
pub fn embedded_pid() -> Option<u32> {
    EMBEDDED.lock().ok().and_then(|guard| guard.as_ref().map(|item| item.pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归：矩形必须先通过 `is_valid` 才允许 attach。
    ///
    /// 前端在控制台尚未布局时会上报 0 尺寸（切 TAB 的瞬间就会发生）。
    /// 不挡这一层就会把一个 1×1 的子窗口挂上去，之后客户机一直显示 1 像素，
    /// 而用户以为机器坏了。
    #[test]
    fn invalid_rect_is_rejected() {
        let empty = ViewRect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
            scale: 1.0,
            viewport_width: 1200.0,
            viewport_height: 800.0,
        };
        let result = attach_with_timeout(999_999, "probe", empty, 0);
        assert!(result.is_err(), "零尺寸矩形必须被拒绝");
        assert!(
            result.unwrap_err().contains("尺寸无效"),
            "报错要说明是尺寸问题，而不是「找不到窗口」"
        );
    }

    /// 回归：找不到进程时给出可执行的原因，而不是笼统失败。
    ///
    /// 这条路径最常见的真实原因是「显示后端不建窗口」（egl-headless），
    /// 报错文案必须点出来，否则用户只会看到「找不到窗口」而无从下手。
    #[test]
    fn missing_window_error_is_actionable() {
        let rect = ViewRect {
            x: 0.0,
            y: 0.0,
            width: 640.0,
            height: 480.0,
            scale: 1.0,
            viewport_width: 1200.0,
            viewport_height: 800.0,
        };
        // 用一个几乎不可能存在的 pid，并把重试窗口压到 0（不等）。
        let result = attach_with_timeout(0x7FFF_FFFE, "probe", rect, 0);
        match result {
            Ok(()) => panic!("不存在的进程不该 attach 成功"),
            Err(error) => {
                assert!(
                    error.contains("显示窗口") || error.contains("宿主窗口"),
                    "报错要指明缺的是窗口: {}",
                    error
                );
            }
        }
    }

    /// 回归：标题兜底不能退化成「匹配任何窗口」。
    ///
    /// 虚拟机名为空时（历史数据或手工改过的 vm.json），标题兜底必须直接放弃，
    /// 否则 `contains("")` 恒真，会把桌面上任意带标题的窗口当成虚拟机窗口挂进来。
    #[test]
    fn title_fallback_ignores_empty_name() {
        assert!(
            find_window_by_title("", 0).is_none(),
            "空名字必须直接放弃标题兜底"
        );
        assert!(
            find_window_by_title("   ", 0).is_none(),
            "纯空白名字同样不行"
        );
    }

    /// 回归：组合查找完全找不到窗口时返回 None，由上层给出可执行原因。
    #[test]
    fn find_vm_window_returns_none_when_absent() {
        assert!(
            find_vm_window(0x7FFF_FFFE, Some("probe"), 0).is_none(),
            "pid 与标题都落空时应返回 None"
        );
    }
}
