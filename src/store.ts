import { create } from "zustand";
import { api } from "./api";
import type { AppSettings, ServiceEnvReport, ServiceStatus, UninstallTargetStatus } from "./types";

interface OpsState {
  services: ServiceStatus[];
  envMap: Record<string, ServiceEnvReport>;
  /** 安装痕迹探测结果（待安装/已安装/远程部署列表）：首次进入修复中心探一次
   *  并记下，切页返回直接复用零重探；只有状态更新（任务结束/启停/修复完成）
   *  或手动「重新检查」才 force 重探——与 envMap 同一套缓存策略 */
  installed: UninstallTargetStatus[];
  installedProbed: boolean;
  installedProbing: boolean;
  /** 探测请求失败（后端未响应等）：与「未安装」区分，且不记入已探过（下次进入重试） */
  installedProbeFailed: boolean;
  probeInstalled: (force?: boolean) => Promise<void>;
  /** 应用启动后的首次检测是否完成——全局状态，切换页面不重置，返回总览不再重复探测 */
  bootstrapped: boolean;
  /** 全量刷新进行中（手动「刷新」/ 应用首次启动检测） */
  loading: boolean;
  error: string | null;
  lastUpdate: Date | null;
  /** 修复中心问题项「去连接配置」→ Redis 管理页：落地后自动弹出连接配置（一次性） */
  redisConfigPending: boolean;
  /** nginx 实际监听端口（读 nginx.conf 的 listen，单一事实源在后端）：
   *  dfy-ui/nginx 的访问地址由它拼装——用户在配置中心改端口（80→88 等）
   *  后卡片/文案立即跟随，不再写死 80。默认 80（未装/未读到时兜底）。 */
  sitePort: number;
  setSitePort: (p: number) => void;
  /** 应用启动时检测一次；已检测过则直接复用缓存（页面切换零开销） */
  bootstrap: () => Promise<void>;
  /** 手动「刷新全部」：状态 + 环境 + 时间戳（状态与环境并行探测） */
  /** 全量刷新：状态 + 环境。
   *  环境默认走缓存（force=false）——进页面/启动直接吃持久缓存，不重探；
   *  envForce=true 用于「状态更新」场景（安装/卸载/启停完成、手动刷新、实时轮询），
   *  强制重探并由后端回写持久缓存。 */
  refreshAll: (opts?: { envForce?: boolean }) => Promise<void>;
  /** 仅刷新环境（不重探服务状态）；force 重探，返回是否成功（供页面给出错误反馈） */
  refreshEnvAll: () => Promise<boolean>;
  /** 局部重探（状态更新场景：启停/安装/修复完成）——只重探 targets 及
   *  依赖它们的目标（后端自动扩展），其余服务吃缓存。不全量刷新 */
  refreshEnvFor: (targets: string[]) => Promise<boolean>;
  /** 单服务刷新：状态 + 该服务环境，局部替换，不触发全量探测 */
  refreshServices: (ids: string[]) => Promise<void>;
  /** 启停/重启后的状态收敛轮询：进程真正出现/退出有延迟（Windows 服务启动、
   *  JVM 拉起、kill 传播），动作返回后立刻探测一次常拿到旧状态 → 按钮不翻。
   *  每 1.5s 重探一次直到达成期望态（约 15s 超时）；每轮结果实时写回 store，
   *  状态一翻按钮/徽章立即跟随。返回是否在超时前达成期望态。 */
  settleService: (id: string, expect: "running" | "stopped") => Promise<boolean>;
  /** 运维事件时间轴刷新信号：安装/卸载/启停等任务事件落库后递增，
   *  时间轴组件订阅它重取——保证「每个事件发生 → 时间轴立即可见」 */
  eventBump: number;
  bumpEvents: () => void;
  /** 标记「去连接配置」引导；Redis 管理页消费后由页面回调清除 */
  setRedisConfigPending: (v: boolean) => void;
}

export const useOpsStore = create<OpsState>((set, get) => ({
  services: [],
  envMap: {},
  installed: [],
  installedProbed: false,
  installedProbing: false,
  installedProbeFailed: false,
  bootstrapped: false,
  loading: false,
  error: null,
  lastUpdate: null,
  redisConfigPending: false,
  sitePort: 80,
  setSitePort: (p) => set({ sitePort: p }),
  setRedisConfigPending: (v) => set({ redisConfigPending: v }),
  eventBump: 0,
  bumpEvents: () => set((s) => ({ eventBump: s.eventBump + 1 })),
  probeInstalled: async (force = false) => {
    const s = get();
    if (s.installedProbing) return; // in-flight 去重
    if (!force && s.installedProbed) return; // 已探过：复用缓存，切页返回零重探
    set({ installedProbing: true });
    try {
      const r = await api.uninstallStatus();
      // 探测明细进 console：target/serviceInstalled/installDir 一目了然，
      // probeVersion 用于核对探测数据出自哪个构建（排查「改了没生效」）
      console.info(
        "[ops] 安装痕迹探测 probeVersion=%s",
        r.probeVersion ?? "?",
        r.targets.map((x) => ({ t: x.target, installed: x.serviceInstalled, dir: x.installDir })),
      );
      set({
        installed: r.targets,
        installedProbed: true,
        installedProbeFailed: false,
        installedProbing: false,
      });
    } catch {
      // 失败不记「已探过」：下次进入自动重试，不拿失败冒充结论
      set({ installedProbeFailed: true, installedProbing: false });
    }
  },
  bootstrap: async () => {
    // 已检测过（应用启动后首次进入任意页面时完成）：直接复用缓存，
    // 切换页面 / 返回总览不再触发全量探测（此前每次 mount 都全量重探，
    // Windows 上一次要十几秒，「正在检测服务状态与环境…」反复出现）。
    // 应用重启后首次进入：后端读磁盘持久缓存（env-report-cache.json）秒回，
    // 仍然不重探——只有状态更新（安装/卸载/启停/手动刷新）才 force 重探。
    if (get().bootstrapped) return;
    await get().refreshAll();
  },
  refreshAll: async (opts) => {
    set({ loading: true, error: null });
    try {
      // 状态与环境并行：二者都是后端全量探测，串行要等两份时间；
      // 环境默认 force=false（持久缓存直接返回，进页面零等待）——只有
      // 状态更新（安装/卸载/启停/手动刷新）才 envForce=true 真重探
      const [services, envList, sitePort] = await Promise.all([
        api.listServices(),
        api.envCheckAll(opts?.envForce === true),
        // nginx 实际 listen（配置中心改端口后访问地址跟随）：单读一次 conf，
        // 失败/未装保持现值（默认 80），不阻塞全量刷新
        api
          .getExternalConfig("nginx")
          .then((r) => {
            const p = Number(
              (r.config as unknown as { listenPort?: string } | null)?.listenPort,
            );
            return Number.isInteger(p) && p >= 1 && p <= 65535 ? p : 80;
          })
          .catch(() => null),
      ]);
      const envMap: Record<string, ServiceEnvReport> = {};
      envList.forEach((r) => (envMap[r.id] = r));
      set({
        services,
        envMap,
        ...(sitePort != null ? { sitePort } : {}),
        loading: false,
        bootstrapped: true,
        lastUpdate: new Date(),
      });
    } catch (e) {
      // allSettled 语义：任一失败也放行 bootstrap（错误由页面 Alert 呈现）
      set({
        loading: false,
        bootstrapped: true,
        error: e instanceof Error ? e.message : String(e),
      });
    }
  },
  refreshEnvAll: async () => {
    try {
      // force=true：「重新检查」/轮询 = 状态更新场景，必须真实重探（不吃持久缓存）
      const envList = await api.envCheckAll(true);
      const envMap: Record<string, ServiceEnvReport> = {};
      envList.forEach((r) => (envMap[r.id] = r));
      set({ envMap, lastUpdate: new Date() });
      return true;
    } catch {
      // 环境检查依赖后端：轮询场景静默降级，手动复检场景由返回值驱动错误提示
      return false;
    }
  },
  refreshEnvFor: async (targets) => {
    if (targets.length === 0) return false;
    try {
      // 局部重探：后端只重探 targets + 依赖它们的目标，其余吃缓存；
      // 返回值是全量报告（含未动的服务），直接整体替换 envMap
      const envList = await api.envCheckAll(true, targets);
      const envMap: Record<string, ServiceEnvReport> = {};
      envList.forEach((r) => (envMap[r.id] = r));
      set({ envMap, lastUpdate: new Date() });
      return true;
    } catch {
      return false;
    }
  },
  refreshServices: async (ids) => {
    // 单服务组合刷新：后端一次快照同时产出状态与环境（原先 status+env 两个
    // 请求各采一份快照，Windows 上 tasklist/netstat 要跑两轮）；并行执行，
    // 失败保留旧值
    await Promise.all(
      ids.map(async (id) => {
        try {
          const { status: svc, env } = await api.refreshService(id);
          set((st) => ({
            services: st.services.map((s) => (s.id === id ? svc : s)),
            envMap: { ...st.envMap, [id]: env },
            lastUpdate: new Date(),
          }));
        } catch {
          /* 单服务探测失败：保留旧值 */
        }
      }),
    );
  },
  settleService: async (id, expect) => {
    const deadline = Date.now() + 15000;
    const want = expect === "running";
    // 首轮立即探测（快场景一次命中），此后每 1.5s 一轮直到期望态或超时
    for (;;) {
      try {
        const { status: svc, env } = await api.refreshService(id);
        set((st) => ({
          services: st.services.map((s) => (s.id === id ? svc : s)),
          envMap: { ...st.envMap, [id]: env },
          lastUpdate: new Date(),
        }));
        if (svc.running === want) return true;
      } catch {
        /* 单次探测失败忽略，下一轮重试 */
      }
      if (Date.now() >= deadline) return false;
      await new Promise((r) => setTimeout(r, 1500));
    }
  },
}));

/** 修复任务 watcher（模块级，独立于组件生命周期）：安装/卸载/部署可能在用户
 *  切离环境检测页之后才完成——组件内轮询随卸载被清掉，就没有任何人重检，
 *  envMap 会一直停在任务前的旧结论。定时器活在模块层跨页面存活，任务结束时
 *  触发一次全量重检（force），保证「任务事件 → 重新检测」的唯一刷新时机。
 *  幂等：已在监视中直接返回；新修复任务启动时调用。 */
let repairWatchTimer: number | null = null;
export function ensureRepairWatch(): void {
  if (repairWatchTimer !== null) return;
  repairWatchTimer = window.setInterval(async () => {
    try {
      const job = await api.envRepairStatus();
      if (!job.running) {
        window.clearInterval(repairWatchTimer!);
        repairWatchTimer = null;
        // 任务结束 = 状态更新（装了/卸了/部署了）→ 局部刷新：只动任务目标
        // 的服务状态与环境（后端自动扩展依赖它的目标），不全量重探
        if (job.target) {
          void useOpsStore.getState().refreshServices([job.target]);
          void useOpsStore.getState().refreshEnvFor([job.target]);
        } else {
          void useOpsStore.getState().refreshAll({ envForce: true });
        }
        // 安装痕迹同步重探（待安装/已安装/远程部署列表跟随任务结果，切页也生效）
        void useOpsStore.getState().probeInstalled(true);
        // 安装/卸载事件已落 ops_events.jsonl → 时间轴立即重取（每个事件都要看到）
        useOpsStore.getState().bumpEvents();
      }
    } catch {
      /* 单次轮询失败忽略，下一轮重试 */
    }
  }, 2500);
}

interface AppSettingsState {
  settings: AppSettings;
  loaded: boolean;
  load: () => Promise<void>;
  apply: (s: AppSettings) => void;
}

/** 默认值：后端未持久化过、或返回的 JSON 缺少字段（老版本二进制/手改配置）时兜底。
 *  0 = 关闭自动轮询——启动时检测一次，此后按需手动/单服务刷新。 */
const DEFAULT_APP_SETTINGS: AppSettings = {
  statusRefreshSecs: 0,
  envRefreshSecs: 0,
  resourceDir: "",
  // 默认远程部署：VerneMQ（部署架构约定，不本地装）
  remoteDeployed: ["vernemq"],
  // 空串 = 云端服务目录用注册表内置默认值
  backendInstallDir: "",
};

/** 应用设置全局状态：App 挂载时加载一次，设置页保存后经 apply 热更新（轮询间隔立即生效）。 */
export const useAppSettingsStore = create<AppSettingsState>((set) => ({
  settings: DEFAULT_APP_SETTINGS,
  loaded: false,
  load: async () => {
    try {
      const s = await api.appSettings();
      // 字段级兜底：缺哪个字段就用默认值补上，避免新开关拿到 undefined
      set({ settings: { ...DEFAULT_APP_SETTINGS, ...s }, loaded: true });
    } catch {
      set({ loaded: true }); // 后端未就绪时保持默认值，静默降级
    }
  },
  apply: (s) => set({ settings: s, loaded: true }),
}));
