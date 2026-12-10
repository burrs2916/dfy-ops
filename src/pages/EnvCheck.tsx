import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Alert,
  Avatar,
  Badge,
  Box,
  Button,
  Chip,
  CircularProgress,
  Collapse,
  Divider,
  FormControlLabel,
  LinearProgress,
  Paper,
  Stack,
  Switch,
  Tab,
  Table,
  TableBody,
  TableCell,
  TableContainer,
  TableHead,
  TableRow,
  Tabs,
  Typography,
} from "@mui/material";
import { alpha } from "@mui/material/styles";
import {
  CheckCircle,
  ContentCopy,
  ErrorOutline,
  HealthAndSafety,
  Pause,
  PlayArrow,
  Refresh,
  TableChart,
} from "@mui/icons-material";
import { useSearchParams } from "react-router-dom";
import { api } from "../api";
import { LOG_BG, ColoredLogLine } from "../components/LogTerminal";
import { MONO_STACK } from "../theme";
import { ensureRepairWatch, useAppSettingsStore, useOpsStore } from "../store";
import type { EnvCheckItem, EnvRepairJob } from "../types";
import { REPAIR_STAGE_LABEL, STATUS_HEX, STATUS_LABEL, TARGET_LABEL } from "./envcheck/shared";
import Stat from "./envcheck/Stat";
import StatusDot from "./envcheck/StatusDot";
import RepairCenter from "./envcheck/RepairCenter";

/** 修复/安装任务日志面板：深底 mono 逐条展示，关键字着色
 *  （ERROR 红 / WARN 黄 / 成功绿）。autoScroll 时自动滚到最新一条。
 *  命名带 Job 前缀，避免和 components/LogTerminal 的共享终端混淆。 */
function JobLogPanel({ logs, autoScroll = false }: { logs: string[]; autoScroll?: boolean }) {
  const boxRef = useRef<HTMLDivElement | null>(null);
  useEffect(() => {
    if (autoScroll && boxRef.current) {
      boxRef.current.scrollTop = boxRef.current.scrollHeight;
    }
  }, [logs, autoScroll]);
  // 任务日志由后端累积推送，长任务可上千条；只渲染尾部，避免 DOM 节点堆积卡顿
  const shown = logs.length > MAX_JOB_LOG_LINES ? logs.slice(-MAX_JOB_LOG_LINES) : logs;
  return (
    <Box
      ref={boxRef}
      sx={{
        maxHeight: 200,
        overflow: "auto",
        bgcolor: LOG_BG,
        borderRadius: 1,
        px: 1.25,
        py: 0.75,
        mt: 0.75,
      }}
    >
      {logs.length > shown.length && (
        <Typography variant="caption" sx={{ display: "block", fontFamily: MONO_STACK, color: "grey.500", mb: 0.5 }}>
          （前 {logs.length - shown.length} 条已省略）
        </Typography>
      )}
      {shown.map((log, i) => (
        <ColoredLogLine key={i} line={log} dimmed={autoScroll && i < shown.length - 1} />
      ))}
    </Box>
  );
}

/** 任务日志面板最多渲染条数 */
const MAX_JOB_LOG_LINES = 2000;

/** 修复任务日志查看器（任务结束后展示）：完整回看安装/卸载过程 + 一键复制传回排查。
 *  此前任务一结束过程日志就从 UI 消失，只剩一行「安装完成」——失败现场无法回溯。 */
function RepairLogView({ job }: { job: EnvRepairJob }) {
  const [open, setOpen] = useState(job.ok === false); // 失败默认展开，成功折叠
  const [copied, setCopied] = useState(false);
  if (job.logs.length === 0) return null;
  const opLabel = job.op === "uninstall" ? "卸载" : "安装";
  const label = job.target ? TARGET_LABEL[job.target] ?? job.target : "";
  const copyLog = async () => {
    try {
      await navigator.clipboard.writeText(job.logs.join("\n"));
      setCopied(true);
      window.setTimeout(() => setCopied(false), 2000);
    } catch {
      /* 剪贴板不可用时静默 */
    }
  };
  return (
    <Paper
      variant="outlined"
      sx={{
        overflow: "hidden",
        // 状态左轨：失败红 / 成功品牌蓝，一眼区分这次任务的结果
        borderLeft: "4px solid",
        borderLeftColor: job.ok === false ? "error.main" : "primary.main",
      }}
    >
      <Stack direction="row" alignItems="center" spacing={1} sx={{ px: 1.75, py: 1 }}>
        {job.ok === false ? (
          <ErrorOutline color="error" fontSize="small" />
        ) : (
          <CheckCircle color="primary" fontSize="small" />
        )}
        <Typography variant="subtitle2" sx={{ fontSize: "0.8rem" }}>
          {label ? `${label} ` : ""}
          {opLabel}日志
        </Typography>
        <Chip
          size="small"
          color={job.ok === false ? "error" : "primary"}
          variant="outlined"
          label={job.ok === false ? "未成功" : "已完成"}
        />
        <Typography variant="caption" color="text.secondary">
          {job.logs.length} 条
        </Typography>
        <Box sx={{ flexGrow: 1 }} />
        <Button
          size="small"
          startIcon={<ContentCopy />}
          onClick={copyLog}
          sx={{ textTransform: "none" }}
        >
          {copied ? "已复制" : "复制日志"}
        </Button>
        <Button size="small" onClick={() => setOpen((o) => !o)} sx={{ textTransform: "none" }}>
          {open ? "收起" : "展开"}
        </Button>
      </Stack>
      <Collapse in={open}>
        <JobLogPanel logs={job.logs} />
      </Collapse>
    </Paper>
  );
}

export default function EnvCheck() {
  // 数据来自全局 store：App 启动时 bootstrap() 已检测一次（store 级去重），
  // 切换页面返回本页直接渲染缓存，不再触发全量重探（此前每次 mount 都全量重探，
  // Windows 上一次要十几秒）
  const { envMap, loading, error, lastUpdate, bootstrap, refreshEnvAll } =
    useOpsStore();
  const [searchParams, setSearchParams] = useSearchParams();
  // 「去安装/去修复」跨页跳入时的初始页签：?tab=repair 直达安装维护（ReadinessCard 的
  // 未安装项跳这里；缺省仍是 check）。只消费一次，之后用户可自由切换。
  const [tab, setTab] = useState<"check" | "repair">(() =>
    searchParams.get("tab") === "repair" ? "repair" : "check",
  );
  const [refreshing, setRefreshing] = useState(false);
  const [onlyProblems, setOnlyProblems] = useState(false);
  // 轮询开关默认关闭：默认策略「启动检测一次 + 按需手动复检」，与总览一致
  const [live, setLive] = useState(false);
  // 「去修复」跳入时的目标服务：滚动定位 + 短暂高亮，让用户不用在长页里翻找
  const [highlightId, setHighlightId] = useState<string | null>(null);

  useEffect(() => {
    const target = searchParams.get("service");
    if (!target || Object.keys(envMap).length === 0) return;
    setSearchParams({}, { replace: true });
    const timer = window.setTimeout(() => {
      document
        .getElementById(`env-report-${target}`)
        ?.scrollIntoView({ behavior: "smooth", block: "start" });
      setHighlightId(target);
      window.setTimeout(() => setHighlightId(null), 2600);
    }, 150);
    return () => window.clearTimeout(timer);
  }, [searchParams, envMap, setSearchParams]);

  // ===== 环境修复（java 分级链路 + 通用资源包/在线链路，共用同一任务状态） =====
  const [repairJob, setRepairJob] = useState<EnvRepairJob | null>(null);
  const [repairNotice, setRepairNotice] = useState<string | null>(null);
  const [repairError, setRepairError] = useState<string | null>(null);
  const repairPollRef = useRef<number | null>(null);

  const reports = useMemo(() => Object.values(envMap), [envMap]);

  useEffect(() => {
    void bootstrap();
  }, [bootstrap]);

  // 切走再回来：轮询随组件卸载被清掉，必须接上后台仍在跑的任务，
  // 否则任务状态丢失、完成提示也收不到
  useEffect(() => {
    let alive = true;
    api
      .envRepairStatus()
      .then((job) => {
        if (!alive) return;
        setRepairJob(job);
        if (job.running) pollRepair();
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // 实时刷新（默认关闭）：按「设置 → 通用」配置的间隔强制复探（force 跳过
  // 后端 60s 缓存），使修复后状态自动反映。间隔 0 时不轮询。
  const envRefreshMs = useAppSettingsStore((s) => s.settings.envRefreshSecs) * 1000;
  useEffect(() => {
    if (!live || envRefreshMs <= 0) return;
    const id = window.setInterval(() => {
      void refreshEnvAll();
    }, envRefreshMs);
    return () => window.clearInterval(id);
  }, [live, refreshEnvAll, envRefreshMs]);
  // 「实时中」只在轮询真正生效时显示：间隔为 0（默认关闭）时如实显示已暂停
  const pollingActive = live && envRefreshMs > 0;

  // 手动「重新检查」：强制重探——用户刚修完环境点复检，必须拿到新结论
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const manualRefresh = useCallback(async () => {
    setRefreshing(true);
    setRefreshError(null);
    // 手动「重新检查」= 用户显式要求更新：环境重探 + 安装痕迹同步真探
    void useOpsStore.getState().probeInstalled(true);
    const ok = await refreshEnvAll();
    if (!ok) {
      setRefreshError("环境检测请求失败");
    }
    setRefreshing(false);
  }, [refreshEnvAll]);

  // 卸载时停止修复轮询
  useEffect(() => {
    return () => {
      if (repairPollRef.current) window.clearInterval(repairPollRef.current);
    };
  }, []);

  /** 修复任务轮询（java 与通用修复共用）：更新任务状态与完成提示。
   *  重检不在这里做——ensureRepairWatch 是模块级 watcher，用户切走后组件
   *  卸载、本轮询被清掉，它仍能等到任务结束并重检一次（唯一重检出口，避免双扫描）。 */
  const pollRepair = useCallback(() => {
    ensureRepairWatch();
    if (repairPollRef.current) window.clearInterval(repairPollRef.current);
    repairPollRef.current = window.setInterval(async () => {
      try {
        const job = await api.envRepairStatus();
        setRepairJob(job);
        if (!job.running) {
          window.clearInterval(repairPollRef.current!);
          repairPollRef.current = null;
          if (job.ok) {
            const label = job.target ? TARGET_LABEL[job.target] ?? job.target : "环境";
            // 重检由模块级 watcher 触发，这里如实告知结果已刷新
            setRepairNotice(`${label} ${job.op === "uninstall" ? "卸载" : "安装"}完成，环境已自动重新检查`);
          } else {
            setRepairError(job.error || "修复未成功，请查看日志或按修复建议手动处理");
          }
        }
      } catch {
        /* 单次轮询失败忽略，下一轮重试 */
      }
    }, 2000);
  }, []);

  /** 修复中心的「一键修复」：资源包优先 → 无包提示。
   *  dfy-backend 走安装前配置确认弹窗，确认后带 externalConfig 落盘。 */
  const startGenericRepair = useCallback(
    async (target: string, externalConfig?: Record<string, string>) => {
      setRepairError(null);
      setRepairNotice(null);
      try {
        const res = await api.startGenericRepair(target, externalConfig);
        if (!res.ok) {
          setRepairError(res.error || "修复启动失败");
          return;
        }
        setRepairNotice(res.message || null);
        pollRepair();
      } catch (e) {
        setRepairError(e instanceof Error ? e.message : String(e));
      }
    },
    [pollRepair]
  );

  /** 修复中心「卸载」：停服务/注销服务（可选删数据目录），任务状态与安装共用。 */
  const startUninstall = useCallback(
    async (target: string, removeData: boolean) => {
      setRepairError(null);
      setRepairNotice(null);
      try {
        const res = await api.startUninstall(target, removeData);
        if (!res.ok) {
          setRepairError(res.error || "卸载启动失败");
          return;
        }
        setRepairNotice(res.message || null);
        pollRepair();
      } catch (e) {
        setRepairError(e instanceof Error ? e.message : String(e));
      }
    },
    [pollRepair]
  );

  // 统计口径：失败/警告 = 问题；「等待上游」是时序说明（依赖没起来），不算问题
  const pending = useMemo(
    () => reports.flatMap((r) => r.items.filter((it) => it.status === "fail" || it.status === "warn")),
    [reports]
  );
  const fail = pending.filter((it) => it.status === "fail").length;
  const warn = pending.filter((it) => it.status === "warn").length;
  const waiting = useMemo(
    () => reports.flatMap((r) => r.items).filter((it) => it.status === "waiting").length,
    [reports]
  );
  const allItems = reports.flatMap((r) => r.items);
  const totalCount = allItems.length;
  const passCount = allItems.filter((it) => it.status === "pass").length;

  // 表格行：每服务的每个检查项一行；「仅看问题项」只留失败/警告
  const tableRows = useMemo(() => {
    const rows: { reportId: string; reportName: string; item: EnvCheckItem; firstOfService: boolean }[] = [];
    for (const r of reports) {
      let first = true;
      for (const item of r.items) {
        if (onlyProblems && item.status !== "fail" && item.status !== "warn") continue;
        rows.push({ reportId: r.id, reportName: r.name, item, firstOfService: first });
        first = false;
      }
    }
    return rows;
  }, [reports, onlyProblems]);

  return (
    <Stack spacing={2}>
      {/* 头部：品牌浅渐变「浮起头卡」——图标章（MUI Avatar rounded + 品牌底）
          + 标题 + 操作按钮 + 状态 meta 行，与下方贴面内容拉开第一层视觉 */}
      <Paper
        elevation={1}
        sx={{
          p: { xs: 2, sm: 2.5 },
          background: `linear-gradient(120deg, ${alpha("#1e3f66", 0.07)} 0%, ${alpha("#1e3f66", 0.015)} 46%, ${alpha("#1e3f66", 0.05)} 100%)`,
        }}
      >
        <Stack
          direction="row"
          justifyContent="space-between"
          alignItems="flex-start"
          flexWrap="wrap"
          useFlexGap
          spacing={1.5}
        >
          <Stack direction="row" spacing={1.75} alignItems="flex-start" sx={{ minWidth: 0 }}>
            <Avatar
              variant="rounded"
              sx={{
                bgcolor: "primary.main",
                color: "#fff",
                width: 46,
                height: 46,
                borderRadius: 2,
                boxShadow: `0 4px 12px ${alpha("#1e3f66", 0.3)}`,
                flexShrink: 0,
              }}
            >
              <HealthAndSafety />
            </Avatar>
            <Box sx={{ minWidth: 0 }}>
              <Typography variant="h5" sx={{ fontWeight: 700, lineHeight: 1.25 }}>
                修复中心
              </Typography>
              <Typography variant="body2" color="text.secondary" sx={{ mt: 0.25, maxWidth: { sm: 560, lg: 720 } }}>
                仅检测运行时依赖（不含构建工具）· 部署产物已预置，此处验证各服务"能否跑起来"
              </Typography>
            </Box>
          </Stack>
          <Stack direction="row" spacing={1} alignItems="center" sx={{ flexShrink: 0 }}>
            <Button
              variant="outlined"
              color={pollingActive ? "success" : "inherit"}
              startIcon={live ? <Pause /> : <PlayArrow />}
              onClick={() => setLive((v) => !v)}
            >
              {pollingActive ? "实时中" : "已暂停"}
            </Button>
            <Button
              variant="contained"
              startIcon={refreshing ? <CircularProgress size={16} color="inherit" /> : <Refresh />}
              onClick={manualRefresh}
              disabled={refreshing || loading}
            >
              重新检查
            </Button>
          </Stack>
        </Stack>
        <Typography variant="caption" color="text.secondary" sx={{ display: "block", mt: 1.25 }}>
          实时刷新{pollingActive ? "中" : "已暂停"} · 上次更新{" "}
          {lastUpdate ? lastUpdate.toLocaleTimeString("zh-CN") : "—"}
        </Typography>
      </Paper>

      {(error || refreshError) && (
        <Alert severity="error">
          {error || refreshError}（请确认运维后端已在 127.0.0.1:18721 运行）
        </Alert>
      )}

      {/* 修复任务进行中：浮起任务卡——顶部细进度条（进行中的动感）+
          阶段 Chip + 日志计数 + 深底实时终端；两个 Tab 共享、随时可见 */}
      {repairJob?.running && (
        <Paper
          elevation={1}
          sx={{ overflow: "hidden", borderLeft: "4px solid", borderLeftColor: "primary.main" }}
        >
          <LinearProgress sx={{ height: 3, borderRadius: 0 }} />
          <Stack direction="row" alignItems="center" spacing={1.25} sx={{ px: 2, py: 1.25 }}>
            <CircularProgress size={16} sx={{ color: "primary.main" }} />
            <Typography variant="subtitle2">
              {repairJob.target
                ? `正在${repairJob.op === "uninstall" ? "卸载" : "安装"} ${TARGET_LABEL[repairJob.target] ?? repairJob.target}`
                : "正在执行环境任务"}
            </Typography>
            <Chip
              size="small"
              variant="outlined"
              color="primary"
              label={REPAIR_STAGE_LABEL[repairJob.stage] ?? repairJob.stage}
            />
            <Box sx={{ flexGrow: 1 }} />
            <Typography variant="caption" color="text.secondary">
              日志 {repairJob.logs.length} 条
            </Typography>
          </Stack>
          {repairJob.logs.length > 0 && (
            <Box sx={{ px: 2, pb: 1.5 }}>
              <JobLogPanel logs={repairJob.logs} autoScroll />
            </Box>
          )}
        </Paper>
      )}

      {/* 修复结果提示（无需修复 / 配置指引 / 安装完成） */}
      {!repairJob?.running && repairNotice && (
        <Alert severity="success" onClose={() => setRepairNotice(null)}>
          {repairNotice}
        </Alert>
      )}
      {!repairJob?.running && repairError && (
        <Alert severity="error" onClose={() => setRepairError(null)}>
          {repairError}
        </Alert>
      )}

      {/* 任务结束后的完整日志：可回看全过程 + 一键复制传回排查（此前一结束就消失） */}
      {!repairJob?.running && repairJob && <RepairLogView job={repairJob} />}

      {/* 页签导航层：白底 Paper 托底，与下方内容区形成「导航 / 内容」两层 */}
      <Paper variant="outlined" sx={{ overflow: "hidden" }}>
        <Tabs value={tab} onChange={(_, v: "check" | "repair") => setTab(v)}>
          <Tab value="check" label="检测结果" />
          <Tab
            value="repair"
            label={
              <Badge color="error" badgeContent={fail + warn > 0 ? fail + warn : undefined}>
                修复中心
              </Badge>
            }
          />
        </Tabs>
      </Paper>

      {tab === "check" && (
        <>
          {!loading && reports.length > 0 && (fail > 0 || warn > 0) && (
            <Alert severity={fail > 0 ? "error" : "warning"}>
              检测到问题 <b>{fail + warn}</b> 项（缺失 {fail} / 警告 {warn}），详见下表「结果」列。
            </Alert>
          )}

          {!loading && reports.length > 0 && (
            <>
              {/* 统计带：elevation 浮起（与下方贴面表格一浮一贴，拉开层次） */}
              <Paper elevation={1} sx={{ px: 2, py: 1.5 }}>
                <Stack direction="row" alignItems="center" flexWrap="wrap" useFlexGap>
                  <Stat value={totalCount} label="检测项总数" />
                  <Divider orientation="vertical" flexItem sx={{ mx: 0.5 }} />
                  <Stat value={passCount} label="满足" color={STATUS_HEX.pass} />
                  <Divider orientation="vertical" flexItem sx={{ mx: 0.5 }} />
                  <Stat value={warn} label="警告" color={STATUS_HEX.warn} />
                  <Divider orientation="vertical" flexItem sx={{ mx: 0.5 }} />
                  <Stat value={fail} label="缺失（阻断）" color={STATUS_HEX.fail} />
                  <Divider orientation="vertical" flexItem sx={{ mx: 0.5 }} />
                  <Stat value={waiting} label="等待上游" color={STATUS_HEX.waiting} />
                  <Box sx={{ flexGrow: 1 }} />
                  <FormControlLabel
                    control={
                      <Switch size="small" checked={onlyProblems} onChange={(e) => setOnlyProblems(e.target.checked)} />
                    }
                    label="仅看问题项"
                    sx={{ flexShrink: 0 }}
                  />
                </Stack>
              </Paper>

              {/* 检测结果总表：区块头（图标章 + 标题 + 说明）与表体 Divider 分区 */}
              <Paper variant="outlined" sx={{ overflow: "hidden" }}>
                <Stack direction="row" alignItems="center" spacing={1} sx={{ px: 2, py: 1.25 }}>
                  <Box
                    sx={{
                      width: 26,
                      height: 26,
                      borderRadius: 1,
                      display: "grid",
                      placeItems: "center",
                      bgcolor: alpha("#1e3f66", 0.08),
                      color: "primary.main",
                      flexShrink: 0,
                    }}
                  >
                    <TableChart fontSize="small" />
                  </Box>
                  <Typography variant="subtitle2">检测结果总表</Typography>
                  <Typography variant="caption" color="text.secondary">
                    按服务分组 · 只展示结果与问题说明
                  </Typography>
                </Stack>
                <Divider />
                <TableContainer>
                  <Table size="small" sx={{ tableLayout: "fixed" }}>
                    <TableHead>
                      <TableRow>
                        <TableCell sx={{ width: 150 }}>服务</TableCell>
                        <TableCell sx={{ width: 230 }}>检查项</TableCell>
                        <TableCell sx={{ width: 110 }}>结果</TableCell>
                        <TableCell>说明</TableCell>
                      </TableRow>
                    </TableHead>
                    <TableBody>
                      {tableRows.length === 0 ? (
                        <TableRow>
                          <TableCell colSpan={4} align="center">
                            <Typography variant="caption" color="text.secondary">
                              {onlyProblems ? "没有问题项——全部检查通过" : "暂无检测结果"}
                            </Typography>
                          </TableCell>
                        </TableRow>
                      ) : (
                        tableRows.map(({ reportId, reportName, item, firstOfService }) => (
                          <TableRow
                            key={`${reportId}::${item.id}`}
                            id={firstOfService ? `env-report-${reportId}` : undefined}
                            sx={{
                              "& td": { verticalAlign: "top", py: 1 },
                              // 服务分组视觉：每组首行品牌色左轨 + 首格浅底，
                              // 长表里「哪几行属于同一服务」一眼可辨
                              ...(firstOfService
                                ? {
                                    borderLeft: "3px solid",
                                    borderLeftColor: "primary.main",
                                    "& td:first-of-type": { bgcolor: alpha("#1e3f66", 0.03) },
                                  }
                                : {}),
                              outline:
                                highlightId === reportId ? "2px solid" : "none",
                              outlineColor: "primary.main",
                              outlineOffset: -2,
                            }}
                          >
                            <TableCell>
                              {firstOfService && (
                                <Typography variant="body2" sx={{ fontWeight: 700 }}>
                                  {reportName}
                                </Typography>
                              )}
                            </TableCell>
                            <TableCell>
                              <Typography variant="body2">{item.name}</Typography>
                            </TableCell>
                            <TableCell>
                              <Stack direction="row" spacing={0.75} alignItems="center">
                                <StatusDot status={item.status} />
                                <Typography
                                  variant="caption"
                                  sx={{ color: STATUS_HEX[item.status], fontWeight: 700 }}
                                >
                                  {STATUS_LABEL[item.status]}
                                </Typography>
                              </Stack>
                            </TableCell>
                            <TableCell>
                              <Typography
                                variant="body2"
                                sx={{
                                  fontFamily: MONO_STACK,
                                  wordBreak: "break-all",
                                  color: "text.secondary",
                                }}
                              >
                                {item.actual}
                              </Typography>
                            </TableCell>
                          </TableRow>
                        ))
                      )}
                    </TableBody>
                  </Table>
                </TableContainer>
              </Paper>
            </>
          )}
        </>
      )}

      {/* 修复中心：CSS 隐藏挂载（不条件卸载）——切换 Tab 不丢 AI 方案 /
          资源扫描 / 安装痕迹等本地状态，返回时零重探 */}
      <Box sx={{ display: tab === "repair" ? "block" : "none" }}>
        <RepairCenter
          repairDisabled={!!repairJob?.running}
          repairRunning={!!repairJob?.running}
          activeTarget={repairJob?.target ?? null}
          onRepair={startGenericRepair}
          onUninstall={startUninstall}
        />
      </Box>

      {(loading || refreshing) && reports.length === 0 ? (
        <Box sx={{ display: "flex", justifyContent: "center", mt: 8 }}>
          <CircularProgress />
        </Box>
      ) : null}
    </Stack>
  );
}
