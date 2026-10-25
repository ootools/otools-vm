import { invokeNative } from '@/sdk/runtime';
import type {
  DiskSpace,
  EngineInfo,
  EnginePreference,
  GlSupport,
  HcsOrphanKillResult,
  HcsOrphans,
  HcsStatus,
  HostInfo,
  HostInterface,
  NetworkBackendStatus,
  QemuInstallStatus,
  QemuPlan,
  VmCreateInput,
  VmSummary,
  VmCloneInput,
  VmResizeDiskInput,
  VmUpdateInput,
  VmWorkspace,
  RosettaStatus,
  SnapshotSupport,
  ViewRect,
  VmSettings,
} from '@/types/vm';

/** 命令层薄封装：一个命令一个方法，业务组件不直接拼字符串。 */
export const VmApi = {
  getWorkspace: () => invokeNative<VmWorkspace>('vm_get_workspace'),
  getEngineInfo: () => invokeNative<EngineInfo>('vm_engine_info'),
  getHostInfo: () => invokeNative<HostInfo>('vm_host_info'),

  create: (input: VmCreateInput) => invokeNative<VmSummary>('vm_create', input),
  update: (input: VmUpdateInput) => invokeNative<VmSummary>('vm_update', input),
  remove: (id: string) => invokeNative<{ ok: boolean }>('vm_delete', { id }),
  clone: (input: VmCloneInput) => invokeNative<VmSummary>('vm_clone', input),
  resizeDisk: (input: VmResizeDiskInput) =>
    invokeNative<VmSummary>('vm_resize_disk', input),
  getRosettaStatus: () =>
    invokeNative<{ status: RosettaStatus }>('vm_rosetta_status').then((result) => result.status),

  /** 宿主网卡清单：桥接 / 仅主机模式下供用户选择具体网卡。 */
  listNetworkInterfaces: () =>
    invokeNative<HostInterface[]>('vm_network_interfaces'),
  /**
   * 网络模式与宿主原生共享的可用性探测。
   *
   * 传 id 时额外返回该虚拟机视角下宿主在客户机里的地址（NAT 下固定 10.0.2.2），
   * 供 UI 直接拼出客户机侧访问路径。
   */
  getNetworkBackend: (id?: string) =>
    invokeNative<NetworkBackendStatus>('vm_network_backend', id ? { id } : {}),

  /**
   * HCS 引擎状态。非 Windows 平台返回 `supported: false`，调用方不必自己判断平台。
   */
  getHcsStatus: () => invokeNative<HcsStatus>('vm_hcs_status'),

  /**
   * HCS 里遗留的孤儿虚拟机。
   *
   * 只在当前引擎确实是 HCS 时才有内容；其它后端恒返回空数组，调用方可以
   * 无脑调用。**不能用 `stop` 清理**：孤儿机器的 spec 多半已被删除，
   * `stop` 要先查 spec 会直接失败，必须走 `killHcsOrphans`。
   */
  getHcsOrphans: () => invokeNative<HcsOrphans>('vm_hcs_orphans'),
  /** 收掉孤儿；不传 id 表示全部清理。 */
  killHcsOrphans: (ids: string[] = []) =>
    invokeNative<HcsOrphanKillResult>('vm_hcs_orphans_kill', { ids }),

  getSettings: () => invokeNative<VmSettings>('vm_get_settings'),

  /**
   * 宿主端能否给 virtio-gpu 开 GL 加速。
   *
   * native 侧要起一个空 QEMU 等 ~1.2 秒才判定，**结果会被缓存**，但首次调用
   * 依然明显慢于普通命令——只在打开虚拟机设置时问一次，别放进列表刷新里。
   */
  getGlSupport: () => invokeNative<GlSupport>('vm_gl_support'),

  /**
   * 切换引擎偏好，**立即生效**（native 侧会重建引擎）。
   *
   * 有虚拟机在运行时会被拒绝——换引擎会丢掉旧引擎的句柄/子进程表，
   * 那些机器会变成谁也管不到的孤儿。前端应先把机器关掉再调。
   */
  setEnginePreference: (preference: EnginePreference) =>
    invokeNative<VmSettings>('vm_set_engine_preference', { preference }),

  /**
   * 重新探测引擎。装完 QEMU 后调用，不必重启宿主。
   *
   * 有虚拟机在跑时会被拒绝（换引擎会让运行中的进程变成没人管的孤儿）。
   */
  reprobeEngine: () => invokeNative<EngineInfo>('vm_engine_reprobe'),

  /** QEMU 一键获取方案：走哪条路、需要用户做什么。 */
  getQemuPlan: () => invokeNative<QemuPlan>('vm_qemu_plan'),
  /** 发起获取。**立即返回**，进度看 `qemuInstallStatus`。 */
  installQemu: () => invokeNative<QemuInstallStatus>('vm_qemu_install'),
  qemuInstallStatus: () => invokeNative<QemuInstallStatus>('vm_qemu_install_status'),

  /**
   * 目录所在卷的可用空间。不传路径时问默认数据目录。
   *
   * 用于在创建对话框里先提示「这块盘还剩多少」，而不是等建盘时才报错。
   */
  getDiskSpace: (path?: string) =>
    invokeNative<DiskSpace>('vm_disk_space', path ? { path } : {}),

  /**
   * 启动虚拟机。
   *
   * `rect` 可选：带上它，native 会在启动后立刻把显示窗口嵌进面板的那块矩形。
   * 不带的话窗口会先独立弹出、等 attach 时才被吸进来，视觉上很跳。
   */
  start: (id: string, rect?: ViewRect) =>
    invokeNative<{ ok: boolean }>('vm_start', rect ? { id, rect } : { id }),
  stop: (id: string) => invokeNative<{ ok: boolean }>('vm_stop', { id }),
  pause: (id: string) => invokeNative<{ ok: boolean }>('vm_pause', { id }),
  resume: (id: string) => invokeNative<{ ok: boolean }>('vm_resume', { id }),

  /** 该虚拟机能否存档（VZ 按配置判定，不是全局开关）。 */
  getSnapshotSupport: (id: string) =>
    invokeNative<SnapshotSupport>('vm_snapshot_support', { id }),
  /** 存档：运行中会先自动暂停，再整机落盘。 */
  saveState: (id: string) => invokeNative<SnapshotSupport>('vm_save_state', { id }),
  /** 恢复：从存档还原整机状态并自动继续运行。 */
  restoreState: (id: string) => invokeNative<SnapshotSupport>('vm_restore_state', { id }),
  discardState: (id: string) => invokeNative<{ ok: boolean }>('vm_discard_state', { id }),

  attachView: (id: string, rect: ViewRect) =>
    invokeNative<{ ok: boolean }>('vm_attach_view', { id, rect }),
  updateViewRect: (id: string, rect: ViewRect) =>
    invokeNative<{ ok: boolean }>('vm_update_view_rect', { id, rect }),
  detachView: (id: string) => invokeNative<{ ok: boolean }>('vm_detach_view', { id }),

  // 释放客户机对鼠标/键盘的独占（SDL grab）。
  // 点进内嵌画面后指针会被锁在客户机里出不来，窗口标题会出现
  // "Press Ctrl-Alt-G to exit grab"，宿主快捷键也被一并吞掉。
  releaseInput: (id: string) =>
    invokeNative<{ ok: boolean; released: number }>('vm_release_input', { id }),

  // 路径选择不放这里：它是「native 优先、宿主 dialog 兜底」的跨平台逻辑，
  // 统一走 `@/sdk/runtime` 的 `pickPath()`，避免出现两套调用方式。

  shutdown: () => invokeNative<{ ok: boolean }>('vm_shutdown'),
};
