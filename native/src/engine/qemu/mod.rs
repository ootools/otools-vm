//! QEMU 后端：非 macOS 宿主，或需要跑非本机架构客户机时的回落路径。
//!
//! 与 VZ 后端的取舍：
//! - **能跑**：virtio-gpu + virtio-blk + virtio-net + 共享目录
//!   （9p 给 Linux 客户机；virtio-fs 给 Windows 客户机，需宿主持有 virtiofsd）；
//! - **不能**：画面走 QEMU 自己的原生窗口（`-display cocoa/gtk/sdl`），
//!   因此剪贴板与「窗口缩放自动改分辨率」需要 SPICE 客户端，v1 不提供。
//!
//! 这条路径刻意保持「薄」：只做进程生命周期 + 参数拼装，不试图在插件里
//! 重写一个 VMM。Apple 芯片上的主力体验始终是 VZ。

pub mod install;
pub mod network;
pub mod smb;
pub mod virtiofs;

/// Windows 上把 QEMU 的显示窗口嵌进宿主面板（窗口重定父）。
#[cfg(target_os = "windows")]
pub mod embed;

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::Mutex;

use super::{Engine, ViewRect};
use crate::model::{
    EngineCaps, EngineInfo, GuestOs, NetworkMode, VmSpec, VmState, BOOT_CDROM, BOOT_DISK,
    BOOT_NET, BOOT_USB,
};

/// 一台被本进程托管的 QEMU 子进程。
struct ManagedVm {
    child: Child,
    /// QEMU HMP monitor 端口（绑在 127.0.0.1），供优雅关机用；0 表示未启用。
    monitor_port: u16,
    /// 该虚拟机名下的 virtiofsd 守护进程，随 QEMU 一起退出。
    virtiofsd: Vec<virtiofs::Daemon>,
    /// 本次启动时由本插件创建的宿主原生共享名（停止时删掉，避免越积越多）。
    /// 只有真正由我们创建成功的才会进这个列表——用户自己建的共享不动。
    smb_shares: Vec<String>,
}

static CHILDREN: Mutex<Option<HashMap<String, ManagedVm>>> = Mutex::new(None);

fn with_children<R>(work: impl FnOnce(&mut HashMap<String, ManagedVm>) -> R) -> R {
    let mut guard = CHILDREN.lock().unwrap_or_else(|poison| poison.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    work(map)
}

/// 去掉路径里可能误存的包围双引号与首尾空白。
///
/// 旧数据 / 用户手填路径时偶尔会把整条路径用双引号包一层
/// （如 `"D:\foo.iso"`），直接喂给 QEMU 的 `-drive file=...` 会变成
/// `file="D:\foo.iso"`，引号被当成文件名一部分，导致找不到文件。
/// 各平台路径本身都不允许出现 `"`，所以无条件剥掉包围引号是安全的。
fn sanitize_path(path: &str) -> String {
    let trimmed = path.trim();
    let mut out = trimmed.to_string();
    if out.starts_with('"') && out.ends_with('"') && out.len() >= 2 {
        out = out[1..out.len() - 1].trim().to_string();
    }
    out
}

/// 在回环上挑一个空闲端口，交给 QEMU 的 -monitor tcp:... 用。
fn free_localhost_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .ok()
        .and_then(|listener| listener.local_addr().ok())
        .map(|addr| addr.port())
        .unwrap_or(0)
}

/// 往 QEMU monitor 发一条 HMP 命令（如 system_powerdown）。
/// QEMU 刚起来时 monitor 可能还没监听，做短暂重试。返回是否写入成功。
fn send_monitor_command(port: u16, command: &str) -> bool {
    use std::io::Write;
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    for _ in 0..20 {
        if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(1000)));
            if stream.write_all(command.as_bytes()).is_ok() {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// 自动「按任意键从光盘启动」。
///
/// Windows 安装 ISO 的 UEFI 启动会卡在 "Press any key to boot from CD or DVD"
/// 5 秒提示：没人按键就掉到 PXE/HTTP 启动落空、再回到固件循环，用户看到的就是
/// 「启动不了」（BdsDxe 报 DVD Time out）。这里在 VM 启动后的头几秒里经 HMP
/// monitor 发几次 `sendkey`，把提示顶掉，客户机直接进安装盘。
///
/// 用 monitor（HMP）注入而不是 synthetic 键盘消息：既不依赖窗口焦点，也不受
/// SDL 输入捕获影响，稳定可靠。错过的窗口很短（≤5s），所以每 1 秒发一次、
/// 共覆盖约 6 秒，命中即可；落在提示之后的按键只是进客户机的一记无害输入。
fn spawn_boot_key_helper(monitor_port: u16) {
    if monitor_port == 0 {
        return;
    }
    std::thread::spawn(move || {
        // Windows 安装 ISO 的 UEFI 启动会卡在 "Press any key to boot from CD or DVD"
        // 5 秒提示，不按键就掉 PXE。要在提示出现的窗口内注入 sendkey。
        //
        // 实测 5GB 的 Win11 LTSC ISO 在 OVMF 里从固件初始化、读 ISO、到 bootmgr
        // 弹出提示常常要十几到几十秒（首次读盘还受系统缓存影响更慢）。原来只发
        // 15 秒会整段错过窗口，表现就是「进不了安装页面」。
        //
        // 拉长到约 45 秒、每 500ms 一发，并在头 1 秒快速塞几发以防提示出现得极早；
        // 落在提示之后的按键只是进客户机的一记无害输入——安装交互首屏（语言选择）
        // 通常在启动 60 秒后才出现，45 秒窗口不会误触「下一步」。
        let mut delivered = 0u32;
        for _ in 0..5 {
            if send_monitor_command(monitor_port, "sendkey ret\n") {
                delivered += 1;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        for _ in 0..85 {
            if send_monitor_command(monitor_port, "sendkey ret\n") {
                delivered += 1;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        trace_boot_key(monitor_port, delivered);
    });
}

/// 记一条诊断：确认 boot key 助手派发并统计 monitor 注入成功次数（落 embed.log，
/// 不依赖 stderr 可见性），便于事后核实 sendkey 是否真正送达客户机键盘队列。
fn trace_boot_key(port: u16, delivered: u32) {
    eprintln!("[vm] boot key 助手完成（monitor:{port}，送达 {delivered} 次）");
    #[cfg(target_os = "windows")]
    crate::engine::qemu::embed::trace(&format!(
        "boot key 助手完成 monitor:{port} 送达 {delivered} 次"
    ));
    #[cfg(not(target_os = "windows"))]
    let _ = (port, delivered);
}

/// 释放 QEMU 对鼠标/键盘的独占（SDL grab）。
///
/// 点击内嵌画面后 SDL 会 grab 输入，窗口标题变成
/// "… - Press Ctrl-Alt-G to exit grab"，此时指针被锁在客户机里出不来，
/// 宿主侧快捷键也被一并吞掉——用户看到的就是「鼠标点击进去无法逃逸」。
///
/// 经 monitor 注入 Ctrl-Alt-G 释放：既不依赖窗口焦点，也不受宿主快捷键
/// 被客户机吞掉的影响，是这个后端唯一可靠的释放通道。
///
/// `id` 为 None 时对所有运行中的虚拟机释放。返回成功释放的台数。
pub fn release_input(id: Option<&str>) -> Result<usize, String> {
    // 先在锁内把端口抄出来，锁外再发命令：send_monitor_command 会阻塞重试，
    // 不该一直占着 CHILDREN 的锁。
    let targets: Vec<(String, u16)> = with_children(|map| {
        map.iter()
            .filter(|(key, _)| match id {
                Some(want) => key.as_str() == want,
                None => true,
            })
            .map(|(key, vm)| (key.clone(), vm.monitor_port))
            .collect()
    });

    let mut released = 0usize;
    let mut failures: Vec<String> = Vec::new();
    for (key, port) in targets {
        if port == 0 {
            failures.push(format!("{key} 未启用 monitor"));
            continue;
        }
        if send_monitor_command(port, "sendkey ctrl-alt-g\n") {
            released += 1;
        } else {
            failures.push(format!("{key} 的 monitor 连不上"));
        }
    }

    if released > 0 {
        Ok(released)
    } else if failures.is_empty() {
        Err("当前没有运行中的虚拟机".to_string())
    } else {
        Err(failures.join("；"))
    }
}

/// 优雅关机：经 monitor 发 ACPI 电源键（system_powerdown），等客户机自行退出；
/// 超时或没配 monitor 再强杀兜底。
///
/// 直接 kill() 对 Windows 客户机等于拔电，NTFS 有损坏风险；电源键让客户机走正常关机流程。
fn graceful_shutdown(vm: &mut ManagedVm) {
    let powered = if vm.monitor_port != 0 {
        send_monitor_command(vm.monitor_port, "system_powerdown\n")
    } else {
        false
    };
    if powered {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            match vm.child.try_wait() {
                Ok(Some(_)) => {
                    let _ = vm.child.wait();
                    return;
                }
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
                Err(_) => break,
            }
        }
    }
    let _ = vm.child.kill();
    let _ = vm.child.wait();
}

/// 连接 monitor 发一条命令并把回读内容收回来（用于 info 类查询）。
fn query_monitor(port: u16, command: &str) -> Option<String> {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    for _ in 0..20 {
        if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
            let _ = stream.set_write_timeout(Some(Duration::from_millis(1000)));
            if stream.write_all(command.as_bytes()).is_ok() {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                let deadline = std::time::Instant::now() + Duration::from_millis(700);
                while std::time::Instant::now() < deadline {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        Err(_) => break,
                    }
                }
                return Some(String::from_utf8_lossy(&buf).to_string());
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

/// QEMU 二进制的候选路径，**顺序即优先级**。
///
/// **先找随插件分发的副本**，再找系统安装的：用户不该为了用虚拟机先自己装
/// 一个 QEMU；系统里装了别的版本也不该抢在前面——版本不确定会让参数兼容性
/// 变成玄学。
fn binary_candidates(arch: &str) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    for bundled in bundled_candidates() {
        candidates.push(bundled.to_string_lossy().to_string());
    }
    candidates.extend([
        format!("qemu-system-{}", arch),
        "/opt/homebrew/bin/qemu-system-aarch64".to_string(),
        "/usr/local/bin/qemu-system-aarch64".to_string(),
        "/opt/homebrew/bin/qemu-system-x86_64".to_string(),
        "/usr/local/bin/qemu-system-x86_64".to_string(),
        "qemu-system-x86_64".to_string(),
    ]);
    // Windows 上 `winget install SoftwareFreedomConservancy.QEMU` 装到 Program
    // Files，**不会**进 PATH —— 而「一键获取」走的正是这条路。不列在这里，
    // 刚装完的用户会看到「未找到 QEMU」，等于安装按钮白按。
    #[cfg(target_os = "windows")]
    {
        candidates.push(format!("C:/Program Files/qemu/qemu-system-{}.exe", arch));
        candidates.push(format!(
            "C:/Program Files (x86)/qemu/qemu-system-{}.exe",
            arch
        ));
    }
    candidates
}

/// 探测宿主端能否用 `-display egl-headless,gl=on` 跑 virtio-gpu 的 GL 加速。
///
/// 判据是「**进程能否存活**」，不是「输出里有没有错误」：
/// - 成功 ⇒ 带 `-S` 的 QEMU 会一直挂着（暂停态），不会自己退出；
/// - 失败 ⇒ QEMU 启动即报错退出（实测 `-display none` 配 GL 设备 exit code = 1）。
///
/// 早期版本靠匹配输出文本，结果把「起了进程但没等它初始化」误判成成功，
/// 反过来又在 `kill` 太早时拿不到输出而误判成失败。存活判据没有这个歧义。
///
/// 结果静态缓存：探测要起进程并等 ~1.2 秒，不该每次查能力都跑一遍。
pub fn probe_gl_support() -> bool {
    use std::sync::OnceLock;
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(probe_gl_support_uncached)
}

fn probe_gl_support_uncached() -> bool {
    if cfg!(target_os = "macos") {
        // macOS 走 VZ 时根本不用 QEMU 的画面；即便回落 QEMU，用 cocoa 后端
        // 也拿不到 GL。这里直接判否，避免起一个无用的子进程。
        return false;
    }
    let arch = if cfg!(target_arch = "aarch64") { "aarch64" } else { "x86_64" };
    let Some(binary) = binary_candidates(arch).into_iter().find(|candidate| {
        crate::process::command(candidate)
            .arg("--version")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }) else {
        return false;
    };

    let Ok(mut child) = crate::process::command(&binary)
        .args([
            "-M",
            "q35",
            "-m",
            "128",
            "-device",
            "virtio-vga-gl",
            "-display",
            "egl-headless,gl=on",
            "-S",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };

    // GL 初始化在 QEMU 早期就完成（失败会立刻退）。给足时间再判定，
    // 窗口太短会把「还没初始化完」当成成功。
    std::thread::sleep(std::time::Duration::from_millis(1200));
    let alive = matches!(child.try_wait(), Ok(None));
    let _ = child.kill();
    let _ = child.wait();
    alive
}

/// 经 monitor 查询当前实际生效的加速器（HMP info accelerators）。
/// 只返回能识别的名字；读不到/解析不出返回 None（前端不提示，避免误报）。
fn detect_active_accel(port: u16) -> Option<String> {
    let reply = query_monitor(port, "info accelerators\n")?;
    let lower = reply.to_lowercase();
    // 输出形如 "Accelerators: tcg"；硬件名优先于 tcg 判定，避免把可用的 whpx 误报成软件模拟。
    for name in ["whpx", "hvf", "kvm", "tcg"] {
        if lower.contains(name) {
            return Some(name.to_string());
        }
    }
    None
}

/// 安装介质光盘的总线与设备名。
///
/// Windows 客户机必须用 IDE/ATAPI：boot.wim 读不到 virtio 光盘，装到一半会找不到系统盘。
/// 返回 (总线, 设备名)：IDE → ("ide", "ide-cd")，virtio → ("virtio", virtio 块设备)。
fn cdrom_bus_and_device(spec: &VmSpec) -> (&'static str, String) {
    match spec.os {
        GuestOs::Windows => ("ide", "ide-cd".to_string()),
        _ => ("virtio", virtio_blk_device().to_string()),
    }
}

/// virtio 块设备的设备名按架构选：x86_64 走 PCI，arm64 的 virt 机器走 mmio。
fn virtio_blk_device() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "virtio-blk-device"
    } else {
        "virtio-blk-pci"
    }
}

/// 启动顺序 → bootindex。越靠前 index 越小（从 1 起）；
/// 不在列表里的设备不设 bootindex，QEMU 给最低优先级（仍可启动）。
///
/// **不能同时用 -boot order=**：QEMU 文档明确说两者混用是未定义行为，
/// 固件很可能不从预期设备启动。所以这里只走 bootindex 一条路。
fn boot_index(spec: &VmSpec, device: &str) -> Option<usize> {
    effective_boot_order(spec)
        .iter()
        .position(|entry| entry == device)
        .map(|position| position + 1)
}

/// 系统盘是否还是「空的」——既没有 MBR 签名也没有 GPT 头。
///
/// 新建的 raw 磁盘是全零的稀疏文件，UEFI 从它启动必定失败。首次安装时
/// 必须让安装介质排到磁盘前面，否则固件会先啃空盘，表现就是
/// 「启动不了 / 永远进不了安装页面」。
///
/// 只读文件头部判断，40GB 的盘也只要几 KB IO，不扫全盘。
fn disk_is_empty(path: &str) -> bool {
    use std::io::Read;
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        // 读不到就当作空盘：让安装介质优先，这个方向不会比啃空盘更糟。
        Err(_) => return true,
    };
    let mut head = [0u8; 1024];
    let read = match file.read(&mut head) {
        Ok(n) => n,
        Err(_) => return true,
    };
    if read < 512 {
        return true;
    }
    // MBR 结束标志 0x55AA。
    if head[510] == 0x55 && head[511] == 0xAA {
        return false;
    }
    // GPT 头签名 "EFI PART"（位于 LBA1，即偏移 512）。
    if read >= 520 && &head[512..520] == b"EFI PART" {
        return false;
    }
    true
}

/// 实际生效的启动顺序。
///
/// 与 `spec.boot_order` 唯一的差别：系统盘还是空的、且确实挂了安装介质时，
/// 把 cdrom 顶到最前面。用户配置的 ["disk","cdrom","net"] 在空盘阶段会让
/// 固件先啃空盘，安装界面永远出不来。
///
/// 装完系统后磁盘有了分区表，这条规则自动失效，顺序回到用户配置——
/// Windows 安装第二阶段本就该从硬盘继续，正好对上。
fn effective_boot_order(spec: &VmSpec) -> Vec<String> {
    let mut order = spec.boot_order.clone();
    let has_installer = spec
        .installer_path
        .as_deref()
        .map(|path| !path.trim().is_empty())
        .unwrap_or(false);
    if !has_installer || !disk_is_empty(&spec.disk_path) {
        return order;
    }
    match order.iter().position(|entry| entry == BOOT_CDROM) {
        Some(0) => {}
        Some(position) => {
            order.remove(position);
            order.insert(0, BOOT_CDROM.to_string());
        }
        // 用户没把 cdrom 排进启动顺序，但确实挂了安装介质：补上并保证优先，
        // 否则 ISO 拿不到 bootindex，固件仍可能先啃空盘。
        None => order.insert(0, BOOT_CDROM.to_string()),
    }
    order
}

/// 常见 OVMF/AAVMF 固件位置（尽力而为；找不到会让用户手动指定）。
/// 用正斜杠，Rust/QEMU 在 Windows 上都能接受，免去反斜杠转义。
fn ovmf_candidates(arch: &str) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    if arch == "arm64" {
        paths.extend([
            "/usr/share/AAVMF/AAVMF_CODE.fd".to_string(),
            "/usr/share/edk2/aarch64/QEMU_EFI.fd".to_string(),
            "/opt/homebrew/share/qemu/edk2-aarch64-code.fd".to_string(),
            "/usr/local/share/qemu/edk2-aarch64-code.fd".to_string(),
        ]);
    } else {
        // 新版 QEMU（2024 起的 9.x/10.x）把固件平铺到 share/ 下，文件名为
        // `edk2-x86_64-code.fd`（非安全启动）与 `edk2-x86_64-secure-code.fd`；
        // 旧版则在 share/edk2-ovmf/x64/ 或 share/OVMF/ 下叫 OVMF_CODE.4m.fd。
        // 两类都要认，且新版优先——否则装了新版 QEMU 却起不来 UEFI 虚机。
        //
        // 顺带认一下「一键获取」装到插件数据目录的情况（install_root/share/...），
        // 虽然现在用户多走 winget 落到 Program Files，但路径一旦漂移就又变哑炮。
        let install_root = install::install_root();
        paths.extend([
            "C:/Program Files/qemu/share/edk2-x86_64-code.fd".to_string(),
            "C:/Program Files/qemu/share/edk2-x86_64-secure-code.fd".to_string(),
            "C:/Program Files/qemu/share/edk2-ovmf/x64/OVMF_CODE.4m.fd".to_string(),
            "C:/Program Files/qemu/share/OVMF/OVMF_CODE.4m.fd".to_string(),
            "C:/Program Files/qemu/share/edk2/x64/OVMF_CODE.4m.fd".to_string(),
            install_root
                .join("share/edk2-x86_64-code.fd")
                .to_string_lossy()
                .to_string(),
            install_root
                .join("share/edk2-x86_64-secure-code.fd")
                .to_string_lossy()
                .to_string(),
            install_root
                .join("share/edk2-ovmf/x64/OVMF_CODE.4m.fd")
                .to_string_lossy()
                .to_string(),
            "/usr/share/OVMF/OVMF_CODE.4m.fd".to_string(),
            "/usr/share/edk2/x64/OVMF_CODE.4m.fd".to_string(),
            "/usr/share/edk2-ovmf/x64/OVMF_CODE.4m.fd".to_string(),
            "/usr/share/qemu/edk2-x86_64-code.fd".to_string(),
            "/usr/share/qemu/edk2-x86_64-secure-code.fd".to_string(),
            "/opt/homebrew/share/qemu/edk2-x86_64-code.fd".to_string(),
            "/usr/local/share/qemu/edk2-x86_64-code.fd".to_string(),
        ]);
    }
    paths
}

pub struct QemuEngine {
    binary: PathBuf,
    version: String,
    arch: String,
    /// 运行时探测到的实际加速器（whpx/tcg/…），启动后经 monitor 查询并缓存。
    active_accel: std::sync::Mutex<Option<String>>,
}

impl QemuEngine {
    pub fn create_or_noop(_reason: String) -> Self {
        match Self::detect() {
            Some(engine) => engine,
            None => Self {
                binary: PathBuf::new(),
                version: String::new(),
                arch: String::new(),
                active_accel: std::sync::Mutex::new(None),
            },
        }
    }

    fn detect() -> Option<Self> {
        let arch = if cfg!(target_arch = "aarch64") { "aarch64" } else { "x86_64" };

        for candidate in binary_candidates(arch) {
            if let Ok(output) = crate::process::command(&candidate).arg("--version").output() {
                if output.status.success() {
                    let text = String::from_utf8_lossy(&output.stdout).to_string();
                    let version = text
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let resolved = resolve_binary(&candidate);
                    return Some(Self {
                        binary: resolved,
                        version,
                        arch: arch.to_string(),
                        active_accel: std::sync::Mutex::new(None),
                    });
                }
            }
        }
        None
    }

    fn is_available(&self) -> bool {
        !self.binary.as_os_str().is_empty()
    }

    /// 解析 UEFI 固件（OVMF）路径。
    ///
    /// 仅当规格选了 `uefi` 才解析：优先用户显式的 `firmware_path`，否则按平台常见位置探测。
    /// 都找不到就报错（而不是默默退回 BIOS）——Windows 11 等没有 UEFI 起不来。
    fn resolve_ovmf(&self, spec: &VmSpec) -> Result<Option<String>, String> {
        if spec.firmware != "uefi" {
            return Ok(None);
        }
        if let Some(path) = spec.firmware_path.as_deref() {
            if !path.trim().is_empty() {
                if std::path::Path::new(path).is_file() {
                    return Ok(Some(path.to_string()));
                }
                return Err(format!("UEFI 固件文件不存在：{}", path));
            }
        }
        for candidate in ovmf_candidates(spec.arch.as_str()) {
            if std::path::Path::new(&candidate).is_file() {
                return Ok(Some(candidate));
            }
        }
        Err("已选择 UEFI 但未找到 OVMF 固件，请在虚拟机设置里指定固件文件路径".to_string())
    }

    /// QEMU 的 `-display` 参数。
    ///
    /// Windows 用 `sdl`：它会建一个真正的顶层窗口，我们靠 `SetParent` 把它
    /// 嵌进面板（见 `embed` 模块）。**不能用 `egl-headless`** —— 那个后端
    /// 根本不创建窗口，没有 HWND 可挂，也就无从内嵌。
    ///
    /// 代价是「GL」与「内嵌」在 Windows 上暂时二选一：`sdl,gl=on` 虽然能跑
    /// （实测通过），但 GL 与重定父同时生效需要额外验证，先不叠加。
    fn display_arg() -> &'static str {
        if cfg!(target_os = "macos") {
            "cocoa"
        } else if cfg!(target_os = "windows") {
            "sdl"
        } else {
            "gtk"
        }
    }

    /// 加速后端。
    ///
    /// Windows 优先系统虚拟化平台 WHPX（Windows Hypervisor Platform），拿不到时
    /// 回落到 TCG 软件模拟而不是启动失败——没开「Windows Hyper-V 平台」的用户至少能跑起来。
    /// macOS 用 HVF，Linux 用 KVM；它们也都会在没有硬件虚拟化时由 QEMU 自己退回 TCG。
    /// 加速后端。
    ///
    /// Windows 上可被 `spec.accelerator` 覆盖（auto / whpx / tcg）：用于排查 WHPX
    /// 对键盘中断的模拟缺陷——强制 `tcg` 能绕开 WHPX 软件层面复现/规避。其余平台
    /// 忽略覆盖，走各自默认的 hvf / kvm（macOS 用 HVF，Linux 用 KVM）。
    fn accelerator(spec: &VmSpec) -> &'static str {
        if cfg!(target_os = "macos") {
            "hvf"
        } else if cfg!(target_os = "windows") {
            match spec.accelerator.as_str() {
                "whpx" => "whpx",
                "tcg" => "tcg",
                // auto 与未知值都回落到默认组合：优先 WHPX，拿不到再 TCG。
                _ => "whpx:tcg",
            }
        } else {
            "kvm"
        }
    }

    fn machine_type() -> &'static str {
        if cfg!(target_arch = "aarch64") {
            "virt"
        } else {
            "q35"
        }
    }

    /// WHPX 下给 Windows 客户机的 CPU 模型：在默认 `qemu64` 基础上叠加 Hyper-V
    /// 启发式（enlightenments），让客户机改用合成中断 / 虚拟 APIC 路径（SynIC /
    /// VP assist），规避 WHPX 对模拟 APIC 中断投递的缺陷（vm.log:
    /// `Ignoring request for interrupt vector 0`）。这与 VMware / 真 Hyper-V 把
    /// hypervisor 接口暴露给客户机的做法一致，键盘 IRQ1 才能正常投递。
    ///
    /// 仍以 `qemu64` 为基（与「不写 -cpu」时的默认行为等价），只增量叠加 hv-*，
    /// 不引入新的 CPU 特性依赖，回归风险最低。
    fn whpx_cpu_model() -> &'static str {
        "qemu64,hv-relaxed,hv-vapic,hv-spinlocks=0x1fff,hv-runtime,hv-vpindex,hv-synic,hv-stimer,hv-reset,hv-frequencies"
    }

    /// 音频后端：必须按宿主平台选，否则 QEMU 会因不认识的后端而启动失败。
    ///
    /// 旧实现硬编码 `coreaudio`（macOS 专属），在 Windows / Linux 上直接崩启动。
    fn audio_backend() -> &'static str {
        if cfg!(target_os = "macos") {
            "coreaudio"
        } else if cfg!(target_os = "windows") {
            "dsound"
        } else {
            "alsa"
        }
    }

    fn build_args(&self, spec: &VmSpec, monitor_port: u16, ovmf: Option<&str>) -> Vec<String> {
        let mut args: Vec<String> = Vec::new();
        args.push("-name".into());
        args.push(spec.name.clone());
        let accel = Self::accelerator(spec);
        let mut machine = format!("{},accel={}", Self::machine_type(), accel);
        // WHPX 下把中断控制器交给 QEMU 软件模拟（kernel-irqchip=off），绕过 WHPX
        // 内核态对 legacy PIC / PS/2 键盘中断(IRQ1)的注入缺陷（vm.log 持续
        // "Ignoring request for interrupt vector 0"），让 OVMF 固件阶段的
        // "Press any key" 提示能收到按键；vCPU 仍由 WHPX 硬件加速，不是 TCG 慢速。
        // split 模式 WHPX 不支持（实测报错），故用 off。
        if accel.contains("whpx") {
            machine.push_str(",kernel-irqchip=off");
        }
        args.push("-machine".into());
        args.push(machine);
        if cfg!(target_arch = "aarch64") {
            args.push("-cpu".into());
            args.push("host".into());
        } else if cfg!(target_os = "windows") && cfg!(target_arch = "x86_64") {
            // WHPX 下把 Hyper-V 启发式暴露给客户机：让客户机 OS 走合成中断/SynIC
            // 路径（与 VMware/真 Hyper-V 一致）。固件阶段的 "Press any key" 提示
            // 走 legacy PS/2 + PIC，已由上面的 kernel-irqchip=off（软件模拟中断
            // 控制器）覆盖，hv-* 主要改善进入客户机 OS 后的中断性能。仅当加速器
            // 含 whpx 时叠加；强制 tcg 复测路径下不加。
            if accel.contains("whpx") {
                args.push("-cpu".into());
                args.push(Self::whpx_cpu_model().into());
            }
        }
        // UEFI 固件（OVMF）：Windows 11 等需要；仅在解析到路径时启用。
        //
        // 必须用 pflash 而不是 `-bios`：新版 QEMU 随附的 edk2-x86_64-code.fd 是
        // pflash 格式映像，`-bios` 会报 `could not load PC BIOS` 直接起不来。
        // 旧版 OVMF_CODE.fd 同样推荐走 pflash，所以统一用 pflash 最稳妥。
        // 只读 code 即可启动；NVRAM 用固件内置默认（断电不持久，但不影响开机）。
        if let Some(ovmf) = ovmf {
            args.push("-drive".into());
            args.push(format!(
                "if=pflash,format=raw,readonly=on,file={}",
                sanitize_path(ovmf)
            ));
        }
        args.push("-smp".into());
        args.push(spec.cpus.to_string());
        args.push("-m".into());
        args.push(spec.memory_mb.to_string());

        // 系统盘。
        //
        // bootindex 只能挂在 -device 上，-drive 简写带不了（QEMU 文档：
        // "no way to set a bootindex property ... with -hda / -cdrom"）。
        // 所以只在用户配了启动顺序时展开成长格式；没配就保持简写——
        // 命令行与改动前逐字一致，零回归风险。
        match boot_index(spec, BOOT_DISK) {
            Some(index) => {
                args.push("-drive".into());
                args.push(format!(
                    "if=none,id=sysdisk,format=raw,cache=writethrough,file={}",
                    sanitize_path(&spec.disk_path)
                ));
                args.push("-device".into());
                args.push(format!(
                    "{},drive=sysdisk,bootindex={}",
                    virtio_blk_device(),
                    index
                ));
            }
            None => {
                args.push("-drive".into());
                args.push(format!(
                    "file={},if=virtio,format=raw,cache=writethrough",
                    sanitize_path(&spec.disk_path)
                ));
            }
        }

        // 安装介质。配了启动顺序时同样展开成长格式以携带 bootindex。
        if let Some(installer) = spec.installer_path.as_deref().map(sanitize_path) {
            if !installer.trim().is_empty() {
                match boot_index(spec, BOOT_CDROM) {
                    Some(index) => {
                        let (_, device) = cdrom_bus_and_device(spec);
                        args.push("-drive".into());
                        args.push(format!(
                            "if=none,id=instcd,media=cdrom,readonly=on,file={}",
                            installer
                        ));
                        args.push("-device".into());
                        args.push(format!("{},drive=instcd,bootindex={}", device, index));
                    }
                    None => {
                        let (bus, _) = cdrom_bus_and_device(spec);
                        args.push("-drive".into());
                        args.push(format!(
                            "file={},if={},media=cdrom,readonly=on",
                            installer, bus
                        ));
                    }
                }
            }
        }

        // VirtIO 驱动 ISO（virtio-win 等）：以 IDE 光盘附加，Windows 安装「加载驱动」可直接读取。
        if let Some(iso) = spec.driver_iso.as_deref().map(sanitize_path) {
            if !iso.trim().is_empty() {
                args.push("-drive".into());
                args.push(format!("file={},if=ide,media=cdrom,readonly=on", iso));
            }
        }

        // U 盘介质：RAW 磁盘镜像以 USB 大容量存储设备挂入，客户机里就是一个 U 盘，
        // 可在启动顺序里当启动项（SeaBIOS / OVMF 都能从 usb-storage 引导）。
        //
        // 不指定 bus：QEMU 会挂到机器默认的 USB 总线上，与 usb-kbd / usb-tablet 同一条。
        // 万一宿主 QEMU 没编译 USB 支持，QEMU 会明确报 "No 'USB' bus found"，
        // 比静默不出现要好。
        if let Some(media) = spec.usb_media.as_deref().map(sanitize_path) {
            if !media.trim().is_empty() {
                args.push("-drive".into());
                args.push(format!("if=none,id=usbmedia,format=raw,file={}", media));
                args.push("-device".into());
                let mut device = "usb-storage,drive=usbmedia".to_string();
                if let Some(index) = boot_index(spec, BOOT_USB) {
                    device.push_str(&format!(",bootindex={}", index));
                }
                args.push(device);
            }
        }

        // 网络：按网络模式拼后端（NAT / 桥接 / 仅主机），见 network 模块。
        // 端口转发只在 NAT 下有意义——`VmSpec::validate` 已拦掉其它组合。
        match network::build_netdev(spec) {
            Ok(net_args) => args.extend(net_args),
            Err(error) => {
                // build_args 返回 Vec 而不是 Result，这里退回 NAT 保证一定能起，
                // 同时把原因写进日志——真正的拦截在 validate 里，走不到这里。
                eprintln!("[vm] 网络后端构造失败，回落到 NAT: {}", error);
                args.push("-netdev".into());
                args.push("user,id=net0".into());
            }
        }
        args.push("-device".into());
        let mut net_device = "virtio-net-pci,netdev=net0".to_string();
        if let Some(index) = boot_index(spec, BOOT_NET) {
            net_device.push_str(&format!(",bootindex={}", index));
        }
        args.push(net_device);

        // USB 控制器：q35 等机器默认不带 USB 总线，必须先建控制器，
        // 否则后面的 usb-kbd / usb-tablet / usb-storage 会因找不到 usb-bus 直接退出
        // （报错 "No 'usb-bus' bus found for device 'usb-kbd'"）。
        // qemu-xhci 是跨平台通用的 XHCI 控制器，自动提供 usb-bus。
        args.push("-device".into());
        args.push("qemu-xhci".into());

        // 显示与输入
        args.push("-device".into());
        args.push("virtio-gpu-pci".into());
        // 键盘用机器自带的 PS/2（i8042）键盘，而不是 usb-kbd：HMP `sendkey` 对 USB
        // 键盘的注入在 QEMU 里不可靠——实测 90 次 sendkey 全部「送达」成功（monitor
        // 返回 ok），但 Windows bootmgr 的 "Press any key" 提示毫无反应，客户机照旧
        // 卡在 DVD Time out → PXE。改用 PS/2 键盘后 HMP 注入能被 OVMF / bootmgr 稳定
        // 读取，自动按键顶掉提示才真正生效。q35 机器默认带 i8042 PS/2 键盘，无需额外加。
        // 鼠标保留 usb-tablet：绝对坐标对缩放后的内嵌窗口定位更准（PS/2 鼠标是相对坐标）。
        args.push("-device".into());
        args.push("usb-tablet".into());
        args.push("-device".into());
        args.push("virtio-rng-pci".into());
        if spec.audio {
            let backend = Self::audio_backend();
            if !backend.is_empty() {
                args.push("-audiodev".into());
                args.push(format!("{},id=snd0", backend));
                args.push("-device".into());
                args.push("virtio-sound-pci,audiodev=snd0".into());
            }
        }

        // 共享目录（9p）：客户机 mount -t 9p -o trans=virtio <tag> /mnt/<tag>
        // 走 SMB 的项由宿主文件服务承担，不挂进客户机设备树，这里必须排除，
        // 否则同一目录会既当 SMB 共享又当 9p 挂载点。
        for dir in spec
            .shared_dirs
            .iter()
            .filter(|dir| !virtiofs::is_virtiofs(dir) && !dir.is_smb())
        {
            let mut opts = format!(
                "local,path={},mount_tag={},security_model=none,multidevs=remap",
                sanitize_path(&dir.host_path), dir.mount_tag
            );
            if dir.read_only {
                opts.push_str(",readonly=on");
            }
            args.push("-virtfs".into());
            args.push(opts);
        }

        // 共享目录（virtio-fs）：每个共享项一个 vhost-user 设备，连到 virtiofs 模块起的 daemon。
        //
        // 两个前提，缺一不可：
        // 1. `memory-backend-memfd` + `-numa node,memdev=mem`：virtio-fs 靠共享内存传数据，
        //    size 必须与 `-m` 一致。加上 `-numa node,memdev=mem` 会替换 QEMU 的默认内存
        //    分配，所以只在真有 virtio-fs 共享项时才加。
        // 2. 宿主持有 virtiofsd（见 `virtiofs::start`）。
        let virtiofs_dirs: Vec<_> = spec
            .shared_dirs
            .iter()
            .filter(|dir| virtiofs::is_virtiofs(dir))
            .collect();
        if !virtiofs_dirs.is_empty() {
            args.push("-object".into());
            args.push(format!(
                "memory-backend-memfd,id=mem,size={}M,share=on",
                spec.memory_mb
            ));
            args.push("-numa".into());
            args.push("node,memdev=mem".into());
        }
        for (index, dir) in virtiofs_dirs.iter().enumerate() {
            let chardev = format!("vfs{}", index);
            args.push("-chardev".into());
            args.push(format!(
                "socket,id={},path={}",
                chardev,
                virtiofs::socket_path(&spec.id, &dir.mount_tag).display()
            ));
            args.push("-device".into());
            args.push(format!(
                "vhost-user-fs-pci,queue-size=1024,chardev={},tag={}",
                chardev, dir.mount_tag
            ));
        }

        // HMP monitor：接在回环 TCP 上，供优雅关机（system_powerdown）使用。
        // 这是本后端唯一的控制通道，画面窗口不带控制台。
        if monitor_port != 0 {
            args.push("-monitor".into());
            args.push(format!("tcp:127.0.0.1:{},server,nowait", monitor_port));
        }

        // 显式关掉 serial/parallel：不配时 QEMU 会把它们默认成 vc（虚拟控制台），
        // 而 SDL 后端会为每个 vc 各开一个窗口——于是同一台机器同时挂着
        // 「VGA 画面 + serial0 + parallel0」好几个窗口（实测窗口标题后缀
        // -0/-1/-2/-3 就是这么来的），悬浮层挑选画面窗口时会被空控制台干扰。
        // 桌面虚拟机用不到串口/并口，直接关掉。真需要串口调试时再做成配置项。
        args.push("-serial".into());
        args.push("none".into());
        args.push("-parallel".into());
        args.push("none".into());

        args.push("-display".into());
        args.push(Self::display_arg().into());

        args
    }
}

/// 随插件分发的 QEMU 副本应当在的位置。
///
/// 目录约定（都在插件自己的数据目录下，卸载插件即随之清掉）：
/// - `~/.otools/local/vm/qemu/bin/`：用户在设置里「一键安装」下载到的位置；
/// - `<插件目录>/runtime/qemu/bin/`：发布包若选择内嵌运行时，也认这里。
///
/// 两者都不存在时返回空，`detect` 自然回落到系统安装的 QEMU。
fn bundled_candidates() -> Vec<PathBuf> {
    let arch = if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x86_64"
    };
    let binary = if cfg!(target_os = "windows") {
        format!("qemu-system-{}.exe", arch)
    } else {
        format!("qemu-system-{}", arch)
    };

    let mut roots: Vec<PathBuf> = Vec::new();
    // 用户级安装（一键安装落这里）。
    roots.push(crate::paths::vm_root_dir().join("qemu").join("bin"));

    // 插件自带运行时：DLL 所在目录的上一级再找 runtime/qemu/bin。
    // Windows 上 DLL 在 <plugin>/lib/，macOS 在 <plugin>/lib/，结构一致。
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().take(4) {
            let candidate = ancestor.join("runtime").join("qemu").join("bin");
            if candidate.is_dir() {
                roots.push(candidate);
            }
        }
    }

    roots.into_iter().map(|root| root.join(&binary)).collect()
}

fn resolve_binary(candidate: &str) -> PathBuf {
    if candidate.contains('/') {
        return PathBuf::from(candidate);
    }
    if let Ok(output) = crate::process::command("sh")
        .arg("-c")
        .arg(format!("command -v {}", candidate))
        .output()
    {
        if output.status.success() {
            let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !path.is_empty() {
                return PathBuf::from(path);
            }
        }
    }
    PathBuf::from(candidate)
}

impl Engine for QemuEngine {
    fn info(&self) -> EngineInfo {
        if !self.is_available() {
            return EngineInfo {
                kind: "qemu".to_string(),
                available: false,
                label: "QEMU".to_string(),
                reason: "未找到 qemu-system-*。可以在设置里一键获取，装好后无需重启宿主。"
                    .to_string(),
                version: String::new(),
                // QEMU 走子进程，不需要 macOS 虚拟化权限。
                host_entitled: true,
                accelerator: None,
                arch: self.arch.clone(),
                caps: EngineCaps::unsupported(),
            };
        }
        EngineInfo {
            kind: "qemu".to_string(),
            available: true,
            label: "QEMU".to_string(),
            reason: String::new(),
            version: self.version.clone(),
            host_entitled: true,
            accelerator: self.active_accel.lock().ok().and_then(|guard| guard.clone()),
            arch: self.arch.clone(),
            caps: EngineCaps {
                // Windows 上靠窗口重定父把 QEMU 的 SDL 窗口嵌进面板（见 embed）。
                // 其它平台仍走 QEMU 自己的窗口，前端会据此退回非内嵌形态。
                native_view: cfg!(target_os = "windows"),
                shared_dirs: true,
                // 9p 覆盖 Linux；virtio-fs 覆盖 Windows（需 virtio-win 的 viofs 驱动）。
                shared_dirs_guests: vec!["linux".to_string(), "windows".to_string()],
                clipboard: false,
                auto_resize: false,
                audio: true,
                snapshots: false,
                // 进程式后端没有写时复制，克隆退化为整盘复制（仍然可用）。
                clone: true,
                resize_disk: true,
                rosetta: false,
                // 桥接 / 仅主机：Windows 走 tap 驱动，macOS 走 vmnet.framework，
                // Linux 走 tap / 宿主网桥。三者都已接通，具体可用性由
                // `vm_network_backend` 命令逐项探测后告诉前端。
                bridged_network: true,
                // QEMU 自己的窗口能显示画面（只是不能内嵌到插件面板里）。
                display_output: true,
                // 宿主端能不能上 virtio-gpu 的 GL。实测确认过 Windows 官方
                // 11.x 发行版带 virglrenderer，但旧版本不带，所以必须探测而不是写死。
                gl_accel: probe_gl_support(),
            },
        }
    }

    fn supports(&self, spec: &VmSpec) -> bool {
        self.is_available() && spec.arch == self.arch
    }

    fn start(&self, spec: &VmSpec) -> Result<(), String> {
        if !self.is_available() {
            return Err(self.info().reason);
        }
        spec.validate()?;
        if !std::path::Path::new(&sanitize_path(&spec.disk_path)).exists() {
            return Err(format!("系统盘不存在：{}", sanitize_path(&spec.disk_path)));
        }

        let mut running = false;
        with_children(|children| {
            if let Some(vm) = children.get_mut(&spec.id) {
                if let Ok(None) = vm.child.try_wait() {
                    running = true;
                }
            }
        });
        if running {
            return Err("虚拟机已在运行".to_string());
        }

        // 桥接 / 仅主机需要宿主侧条件（驱动或特权），启前先探一次，
        // 好给出「装驱动 / 提权」这类可操作提示，而不是 QEMU 的原始报错。
        if spec.network != NetworkMode::Nat {
            network::check_backend(spec.network)?;
            if spec.network.needs_interface() && spec.network_iface.is_none() {
                return Err("桥接 / 仅主机网络需要指定宿主网卡".to_string());
            }
        }

        // virtio-fs 共享目录：先起 daemon 再起 QEMU——QEMU 会连 daemon 的 socket，
        // 顺序反了会连不上；起 QEMU 失败时把已起的 daemon 一并收回。
        let mut virtiofsd: Vec<virtiofs::Daemon> = Vec::new();
        if virtiofs::spec_uses_virtiofs(spec) {
            if !virtiofs::host_supports_virtiofs() {
                return Err(virtiofs::unsupported_reason());
            }
            let daemon = virtiofs::resolve_daemon(spec.virtiofsd_path.as_deref())?;
            for dir in spec.shared_dirs.iter().filter(|dir| virtiofs::is_virtiofs(dir)) {
                virtiofsd.push(virtiofs::start(spec, dir, &daemon)?);
            }
        }

        // 宿主原生 SMB 共享：在起 QEMU 之前建好，客户机一起来就能访问到。
        // 只处理走 SMB 的共享项；9p / virtio-fs 由 QEMU 自己的设备参数承担。
        //
        // 建失败**不**中断启动（用户可能只是想先跑起来），但必须让用户看得见：
        // 插件是 cdylib，eprintln 落到宿主进程 stderr，界面上看不到。这里把失败
        // 原因带出为警告文案，由 start 的返回结果交给前端提示。
        let mut smb_shares: Vec<String> = Vec::new();
        let mut smb_warnings: Vec<String> = Vec::new();
        for dir in spec.shared_dirs.iter().filter(|dir| dir.is_smb()) {
            let name = smb::share_name(dir);
            match smb::ensure_share(dir) {
                Ok(()) => smb_shares.push(name),
                Err(error) => {
                    // 不是我们建的，别放进清理列表。
                    smb_warnings.push(format!("共享「{}」不可用：{}", dir.mount_tag, error));
                }
            }
        }
        if !smb_warnings.is_empty() {
            smb::record_warnings(&spec.id, &smb_warnings);
        }

        let monitor_port = free_localhost_port();
        let ovmf = self.resolve_ovmf(spec)?;
        let args = self.build_args(spec, monitor_port, ovmf.as_deref());
        let log_path = crate::paths::vm_log_path(&spec.id);
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let log = std::fs::File::create(&log_path).ok();

        let mut command = crate::process::command(&self.binary);
        command.args(&args).stdin(Stdio::null());
        // Windows：SDL 默认用 D3D flip-model 渲染器，而 flip-model 交换链无法往
        // WS_CHILD 子窗口里呈现 —— 我们 SetParent 进宿主后画面全黑，摘回顶层窗口
        // 立刻恢复（2026-10-25 桌面摆窗实验证实：同一块窗口，桌面上有完整启动
        // 日志，挂进宿主就纯黑）。强制软件渲染：CPU 位块传输不经过交换链，
        // 子窗口照样能画。SDL2 读 SDL_RENDER_DRIVER，SDL3 读
        // SDL_VIDEO_RENDER_DRIVER，两个都设上。
        #[cfg(target_os = "windows")]
        {
            command.env("SDL_RENDER_DRIVER", "software");
            command.env("SDL_VIDEO_RENDER_DRIVER", "software");
        }
        if let Some(file) = log {
            let cloned = file.try_clone().ok();
            command.stdout(file);
            if let Some(cloned) = cloned {
                command.stderr(cloned);
            }
        } else {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }

        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                for daemon in &mut virtiofsd {
                    daemon.stop();
                }
                for name in &smb_shares {
                    let _ = smb::remove_share(name);
                }
                return Err(format!("启动 QEMU 失败: {}", error));
            }
        };

        // Windows：QEMU 一启动就会把显示窗口弹到屏幕中央，而我们要等前端
        // 上报矩形才能把它嵌进面板。中间这段空窗期用户会看到一个窗口闪出来、
        // 又被吸进面板。这里抢先把窗口藏起来，等 attach 时再显示。
        //
        // 用后台线程而不是阻塞启动流程：等窗口出现最多要几秒，卡住 start
        // 会让「点启动」这段时间界面无响应。
        #[cfg(target_os = "windows")]
        {
            let pid = child.id();
            // 把虚拟机名一起带给隐藏逻辑：`-name` 让 QEMU 窗口标题里带这个名字，
            // 万一按 pid 匹配不到窗口（QEMU 把窗口建在子进程里等），还能按标题兜底。
            let name = spec.name.clone();
            std::thread::spawn(move || embed::hide_until_attached(pid, &name));
        }

        with_children(|children| {
            children.insert(
                spec.id.clone(),
                ManagedVm {
                    child,
                    monitor_port,
                    virtiofsd,
                    smb_shares,
                },
            );
        });

        // 配了安装 ISO：启动后头几秒自动「按任意键从光盘启动」，否则客户机卡在
        // "Press any key to boot from CD or DVD" 提示、掉到 PXE 无限循环（表现即
        // 「启动不了」）。用 monitor 注入，不依赖窗口焦点。
        if spec
            .installer_path
            .as_deref()
            .map(|p| !p.trim().is_empty())
            .unwrap_or(false)
        {
            spawn_boot_key_helper(monitor_port);
        }

        // 起成功后探一次实际加速器，供前端在跑 TCG 软件模拟时提示开启硬件加速。
        if monitor_port != 0 {
            if let Some(accel) = detect_active_accel(monitor_port) {
                if let Ok(mut guard) = self.active_accel.lock() {
                    *guard = Some(accel);
                }
            }
        }
        Ok(())
    }

    fn stop(&self, spec: &VmSpec) -> Result<(), String> {
        let removed = with_children(|children| children.remove(&spec.id));
        if let Some(mut vm) = removed {
            graceful_shutdown(&mut vm);
            for daemon in &mut vm.virtiofsd {
                daemon.stop();
            }
            for name in &vm.smb_shares {
                let _ = smb::remove_share(name);
            }
        }
        Ok(())
    }

    fn pause(&self, _spec: &VmSpec) -> Result<(), String> {
        Err("QEMU 后端暂不支持暂停".to_string())
    }

    fn resume(&self, _spec: &VmSpec) -> Result<(), String> {
        Err("QEMU 后端暂不支持继续".to_string())
    }

    fn state(&self, spec: &VmSpec) -> VmState {
        with_children(|children| match children.get_mut(&spec.id) {
            Some(vm) => match vm.child.try_wait() {
                Ok(None) => VmState::Running,
                Ok(Some(_)) => {
                    children.remove(&spec.id);
                    VmState::Stopped
                }
                Err(_) => VmState::Error,
            },
            None => VmState::Stopped,
        })
    }

    fn last_error(&self, spec: &VmSpec) -> String {
        let path = crate::paths::vm_log_path(&spec.id);
        std::fs::read_to_string(path)
            .map(|text| {
                text.lines()
                    .rev()
                    .take(4)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    }

    fn attach_view(&self, spec: &VmSpec, rect: ViewRect) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            // 取出该机器的子进程，反查它的显示窗口并挂到宿主面板下。
            // 用 `with_children` 而不是再存一份 Child：进程的唯一持有者
            // 必须是 CHILDREN，否则 stop 时会出现两个地方都以为自己能收它。
            let pid_child = with_children(|map| {
                map.get(&spec.id).map(|managed| managed.child.id())
            });
            let Some(pid) = pid_child else {
                return Err("虚拟机未在运行，无法挂载画面".to_string());
            };
            return embed::attach_by_pid(pid, &spec.name, rect);
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (spec, rect);
            Err("QEMU 后端的画面在 QEMU 自己的窗口里，不支持内嵌".to_string())
        }
    }

    fn update_view_rect(&self, _spec: &VmSpec, rect: ViewRect) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            embed::update_rect(rect);
        }
        Ok(())
    }

    fn detach_view(&self, _spec: &VmSpec) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            embed::detach();
        }
        Ok(())
    }

    fn shutdown(&self) {
        with_children(|children| {
            for (_, mut vm) in children.drain() {
                let _ = vm.child.kill();
                let _ = vm.child.wait();
                for daemon in &mut vm.virtiofsd {
                    daemon.stop();
                }
                for name in &vm.smb_shares {
                    let _ = smb::remove_share(name);
                }
            }
        });
    }
}

#[allow(dead_code)]
fn guest_is_linux(spec: &VmSpec) -> bool {
    matches!(spec.os, GuestOs::Linux)
}

#[cfg(test)]
mod build_args_probe_tests {
    use super::*;
    use crate::model::{GuestOs, NetworkMode, VmSpec};

    // 运行时验证 `build_args` 真正拼出的命令行：绕过二进制字符串布局的干扰，
    // 直接确认 q35 机器上 USB 控制器 / 输入设备 / 显示设备都进了参数。
    #[test]
    fn build_args_includes_usb_controller_and_devices() {
        let spec = VmSpec {
            id: "vm-probe".to_string(),
            name: "probe".to_string(),
            os: GuestOs::Windows,
            arch: "x86_64".to_string(),
            cpus: 2,
            memory_mb: 2048,
            disk_path: "C:/vm/probe.raw".to_string(),
            disk_size_gb: 40,
            installer_path: Some("C:/iso/probe.iso".to_string()),
            firmware: "uefi".to_string(),
            firmware_path: None,
            driver_iso: None,
            virtiofsd_path: None,
            network: NetworkMode::Nat,
            network_iface: None,
            boot_order: Vec::new(),
            usb_media: None,
            port_forwards: Vec::new(),
            shared_dirs: Vec::new(),
            clipboard: true,
            auto_resize: true,
            audio: true,
            rosetta: false,
            display_width: 1280,
            display_height: 800,
            notes: String::new(),
            accelerator: "auto".to_string(),
            created_at: 0,
        };
        let engine = QemuEngine::create_or_noop("probe".into());
        let args = engine.build_args(&spec, 0, Some("C:/dummy.fd"));
        let joined = args.join(" ");
        println!("[PROBE build_args] {}", joined);
        assert!(joined.contains("qemu-xhci"), "missing qemu-xhci in: {}", joined);
        // 键盘不再用 usb-kbd（HMP sendkey 对 USB 键盘不可靠），改用机器默认 PS/2 键盘，
        // 命令行里不应再出现 usb-kbd。
        assert!(!joined.contains("usb-kbd"), "should not use usb-kbd: {}", joined);
        assert!(joined.contains("usb-tablet"), "missing usb-tablet in: {}", joined);
        assert!(
            joined.contains("virtio-gpu-pci"),
            "missing virtio-gpu-pci in: {}",
            joined
        );
        // qemu-xhci 必须在 usb-tablet 之前，否则仍会 "No 'usb-bus' bus found"。
        let xhci = joined.find("qemu-xhci").unwrap();
        let tablet = joined.find("usb-tablet").unwrap();
        assert!(xhci < tablet, "xhci must precede usb devices");
    }

    // 复现「WW11」虚拟机的 bug：installerPath 存成了 "\"D:\\foo.iso\""，
    // 路径整体被双引号包了一层，直接喂给 QEMU 会变成 file="D:\foo.iso" 找不到文件。
    // 验证 sanitize_path 把包围引号剥掉，命令行里出现干净的 file=D:/iso/quote.iso。
    #[test]
    fn build_args_strips_quoted_installer_path() {
        let spec = VmSpec {
            id: "vm-quote".to_string(),
            name: "quote".to_string(),
            os: GuestOs::Windows,
            arch: "x86_64".to_string(),
            cpus: 2,
            memory_mb: 2048,
            disk_path: "C:/vm/quote.raw".to_string(),
            disk_size_gb: 40,
            installer_path: Some("\"D:/iso/quote.iso\"".to_string()),
            firmware: "uefi".to_string(),
            firmware_path: None,
            driver_iso: None,
            virtiofsd_path: None,
            network: NetworkMode::Nat,
            network_iface: None,
            boot_order: Vec::new(),
            usb_media: None,
            port_forwards: Vec::new(),
            shared_dirs: Vec::new(),
            clipboard: true,
            auto_resize: true,
            audio: true,
            rosetta: false,
            display_width: 1280,
            display_height: 800,
            notes: String::new(),
            accelerator: "auto".to_string(),
            created_at: 0,
        };
        let engine = QemuEngine::create_or_noop("quote".into());
        let args = engine.build_args(&spec, 0, Some("C:/dummy.fd"));
        let joined = args.join(" ");
        println!("[PROBE quoted installer] {}", joined);
        assert!(!joined.contains("\"D:"), "quotes must be stripped: {}", joined);
        assert!(
            joined.contains("file=D:/iso/quote.iso"),
            "clean installer path expected: {}",
            joined
        );
    }

    // 复现用户报的「启动不了 / 进不了安装页面」：bootOrder 是 [disk, cdrom, net]，
    // 而系统盘是全新空盘 —— UEFI 先啃空盘，安装界面永远出不来。
    // 空盘 + 挂了安装介质时，cdrom 必须顶到最前。
    #[test]
    fn empty_disk_promotes_installer_ahead_of_disk() {
        let spec = VmSpec {
            id: "vm-boot".to_string(),
            name: "boot".to_string(),
            os: GuestOs::Windows,
            arch: "x86_64".to_string(),
            cpus: 2,
            memory_mb: 2048,
            // 路径不存在 => 视为空盘
            disk_path: "C:/vm/definitely-missing.raw".to_string(),
            disk_size_gb: 40,
            installer_path: Some("C:/iso/probe.iso".to_string()),
            firmware: "uefi".to_string(),
            firmware_path: None,
            driver_iso: None,
            virtiofsd_path: None,
            network: NetworkMode::Nat,
            network_iface: None,
            boot_order: vec![
                BOOT_DISK.to_string(),
                BOOT_CDROM.to_string(),
                BOOT_NET.to_string(),
            ],
            usb_media: None,
            port_forwards: Vec::new(),
            shared_dirs: Vec::new(),
            clipboard: true,
            auto_resize: true,
            audio: true,
            rosetta: false,
            display_width: 1280,
            display_height: 800,
            notes: String::new(),
            accelerator: "auto".to_string(),
            created_at: 0,
        };
        let order = effective_boot_order(&spec);
        assert_eq!(order[0], BOOT_CDROM, "空盘时安装介质必须最先: {:?}", order);
        let cdrom = boot_index(&spec, BOOT_CDROM).expect("cdrom 应有 bootindex");
        let disk = boot_index(&spec, BOOT_DISK).expect("disk 应有 bootindex");
        assert!(
            cdrom < disk,
            "cdrom bootindex({}) 必须小于 disk({})",
            cdrom,
            disk
        );
    }

    // 装完系统后磁盘有了分区表，上一条规则要自动失效、回到用户配置 ——
    // Windows 安装第二阶段本就该从硬盘继续。
    #[test]
    fn partitioned_disk_keeps_user_boot_order() {
        let dir = std::env::temp_dir().join("otools-vm-boot-order-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("disk.raw");
        let mut buf = vec![0u8; 512];
        buf[510] = 0x55;
        buf[511] = 0xAA; // MBR 结束标志 => 非空盘
        std::fs::write(&path, &buf).expect("写入临时磁盘镜像");

        let spec = VmSpec {
            id: "vm-boot2".to_string(),
            name: "boot2".to_string(),
            os: GuestOs::Windows,
            arch: "x86_64".to_string(),
            cpus: 2,
            memory_mb: 2048,
            disk_path: path.to_string_lossy().to_string(),
            disk_size_gb: 40,
            installer_path: Some("C:/iso/probe.iso".to_string()),
            firmware: "uefi".to_string(),
            firmware_path: None,
            driver_iso: None,
            virtiofsd_path: None,
            network: NetworkMode::Nat,
            network_iface: None,
            boot_order: vec![
                BOOT_DISK.to_string(),
                BOOT_CDROM.to_string(),
                BOOT_NET.to_string(),
            ],
            usb_media: None,
            port_forwards: Vec::new(),
            shared_dirs: Vec::new(),
            clipboard: true,
            auto_resize: true,
            audio: true,
            rosetta: false,
            display_width: 1280,
            display_height: 800,
            notes: String::new(),
            accelerator: "auto".to_string(),
            created_at: 0,
        };
        let order = effective_boot_order(&spec);
        assert_eq!(
            order[0], BOOT_DISK,
            "磁盘已分区时应回到用户配置: {:?}",
            order
        );
        let _ = std::fs::remove_file(&path);
    }
}
