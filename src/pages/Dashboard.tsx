import { useCallback, useEffect, useState } from "react";
import { MONO_STACK } from "../theme";
import {
  Alert,
  Box,
  Button,
  Card,
  Chip,
  CircularProgress,
  Dialog,
  DialogActions,
  DialogContent,
  DialogTitle,
  Divider,
  Grid,
  IconButton,
  Paper,
  Snackbar,
  Stack,
  Typography,
} from "@mui/material";
import { Close, ContentCopy, DnsOutlined, Download, HealthAndSafety, MoreVert, Pause, PlayArrow, Refresh, Update } from "@mui/icons-material";
import Menu from "@mui/material/Menu";
import MenuItem from "@mui/material/MenuItem";
import { alpha } from "@mui/material/styles";
import { useOpsStore, useAppSettingsStore } from "../store";
import { ServiceCard } from "../components/ServiceCard";
import ReadinessCard from "../components/ReadinessCard";
import { PageHeader } from "../components/PageHeader";
import { api } from "../api";
import { LinkifiedText } from "../components/LinkifiedText";
import type { DiagnosisResponse } from "../types";

/** 首页统计卡：左侧品牌色图标锚点 + 右侧标签/大数字，替代原先的白框裸数字 */
function StatCard({
  label,
  icon,
  children,
}: {
  label: string;
  icon: React.ReactNode;
  children: React.ReactNode;
}) {
  return (
    <Paper variant="outlined" sx={{ p: 2, borderRadius: 2, height: "100%" }}>
      <Stack direction="row" spacing={1.5} alignItems="center">
        <Box
          sx={{
            width: 40,
            height: 40,
            borderRadius: 2,
            display: "grid",
            placeItems: "center",
            bgcolor: alpha("#1e3f66", 0.08),
            color: "#1e3f66",
            flexShrink: 0,
          }}
        >
          {icon}
        </Box>
        <Box sx={{ minWidth: 0 }}>
          <Typography variant="caption" color="text.secondary" sx={{ display: "block", lineHeight: 1.4 }}>
            {label}
          </Typography>
          {children}
        </Box>
      </Stack>
    </Paper>
  );
}

/** 内容分区标题：组名 + 数量徽标 + 延伸分隔线，替代原先孤零零一行灰色小字 */
function SectionHeader({ title, count }: { title: string; count: number }) {
  return (
    <Stack direction="row" spacing={1.5} alignItems="center">
      <Typography variant="overline" color="text.secondary" sx={{ flexShrink: 0 }}>
        {title}
      </Typography>
      <Chip size="small" variant="outlined" label={`${count} 个`} sx={{ flexShrink: 0 }} />
      <Divider sx={{ flex: 1 }} />
    </Stack>
  );
}

export default function Dashboard() {
  const {
    services,
    envMap,
    bootstrapped,
    loading,
    error,
    lastUpdate,
    bootstrap,
    refreshAll,
    refreshEnvAll,
    refreshServices,
  } = useOpsStore();
  const statusRefreshMs = useAppSettingsStore((s) => s.settings.statusRefreshSecs) * 1000;
  const envRefreshMs = useAppSettingsStore((s) => s.settings.envRefreshSecs) * 1000;
  const [snack, setSnack] = useState<{ open: boolean; msg: string; severity: "success" | "error" | "info" }>({
    open: false,
    msg: "",
    severity: "info",
  });
  const [diag, setDiag] = useState<DiagnosisResponse | null>(null);
  const [diagnosing, setDiagnosing] = useState(false);
  const [bulkBusy, setBulkBusy] = useState<null | "start" | "stop">(null);
  const [confirmStop, setConfirmStop] = useState(false);
  const [moreMenu, setMoreMenu] = useState<null | HTMLElement>(null);
  // 轮询开关默认关闭：默认策略是「启动检测一次 + 按需手动/单服务刷新」，
  // 全量探测在 Windows 上开销大，常驻轮询得不偿失（需要时在设置里配间隔）
  const [live, setLive] = useState(false);

  // 首次检测在应用启动时完成（App.tsx → store.bootstrap，store 级去重）。
  // bootstrapped 是全局状态：切换页面再回来直接渲染缓存，不再出现
  // 「正在检测服务状态与环境…」（此前每次 mount 都全量重探）。
  useEffect(() => {
    void bootstrap();
  }, [bootstrap]);

  // 手动「刷新」：状态 + 环境全量并行 + 时间戳（envForce：手动刷新 = 状态更新，
  // 环境必须真重探拿新结论，不吃缓存）
  const manualRefresh = useCallback(() => {
    void refreshAll({ envForce: true });
  }, [refreshAll]);

  // 实时轮询（默认关闭）：开关打开且对应间隔 > 0 才启用
  useEffect(() => {
    if (!live || statusRefreshMs <= 0) return;
    const id = window.setInterval(async () => {
      await refreshAll({ envForce: true });
    }, statusRefreshMs);
    return () => window.clearInterval(id);
  }, [live, refreshAll, statusRefreshMs]);

  useEffect(() => {
    if (!live || envRefreshMs <= 0) return;
    const id = window.setInterval(async () => {
      await refreshEnvAll();
    }, envRefreshMs);
    return () => window.clearInterval(id);
  }, [live, refreshEnvAll, envRefreshMs]);

  const pollingActive = live && statusRefreshMs > 0;

  const diagnosis = async () => {
    setDiagnosing(true);
    try {
      const d = await api.diagnosis();
      setDiag(d);
    } catch (e) {
      setSnack({ open: true, msg: "诊断请求失败：" + (e as Error).message, severity: "error" });
    } finally {
      setDiagnosing(false);
    }
  };

  const copyText = (text: string) => {
    navigator.clipboard?.writeText(text).catch(() => {});
  };

  const exportDiagnosis = () => {
    if (!diag) return;
    const ts = new Date().toLocaleString("zh-CN");
    const lines: string[] = [
      "# DFY 运维平台 - 诊断报告",
      "",
      `生成时间：${ts}`,
      `服务总数：${services.length}`,
      `发现项：${diag.findings.length}`,
      "",
      "## 环境检查",
    ];
    if (diag.envs.length === 0) {
      lines.push("（无环境检查数据）");
    } else {
      diag.envs.forEach((e) =>
        lines.push(`- ${e.name}（${e.id}）：总体 ${e.overall}，缺失项 ${e.items.filter((i) => i.status === "fail" || i.status === "warn").length}`)
      );
    }
    lines.push("", "## 发现项");
    if (diag.findings.length === 0) {
      lines.push("未发现明显异常。");
    } else {
      diag.findings.forEach((f) => {
        lines.push(`- [${f.severity}] ${f.service}：${f.message}`);
        if (f.fixHint) lines.push(`  修复命令：${f.fixHint}`);
      });
    }
    lines.push("");
    if (diag.llmSummary) {
      lines.push("## AI 分析", "", diag.llmSummary);
    } else if (diag.llmNote) {
      lines.push(`（${diag.llmNote}）`);
    }
    const blob = new Blob([lines.join("\n")], { type: "text/markdown;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `dfy-ops-diagnosis-${Date.now()}.md`;
    a.click();
    URL.revokeObjectURL(url);
  };

  const summarize = (r: { ok: boolean; id: string; error?: string | null }[]) =>
    `成功 ${r.filter((x) => x.ok).length}/${r.length}：` +
    r.map((x) => `${x.ok ? "✓" : "✗"} ${x.id}${x.error ? " " + x.error : ""}`).join("，");

  /** 批量启停收敛轮询：进程真正起来/退出有延迟，动作返回后立即刷新一轮
   *  常拿到旧状态 → 卡片按钮不翻。每 1.5s 重探一轮目标服务，直到全部达成
   *  期望态或超时（约 15s）；每轮结果实时写回 store，状态一翻 UI 立即跟随 */
  const settleBulk = async (expect: "running" | "stopped", ids: string[]) => {
    const deadline = Date.now() + 15000;
    const want = expect === "running";
    for (;;) {
      await refreshServices(ids);
      const snap = useOpsStore.getState().services;
      const allSettled = ids.every((tid) => {
        const svc = snap.find((x) => x.id === tid);
        return !svc || svc.running === want;
      });
      if (allSettled || Date.now() >= deadline) return;
      await new Promise((r) => setTimeout(r, 1500));
    }
  };

  const startAll = async () => {
    setBulkBusy("start");
    try {
      const r = await api.startAll();
      // 访问地址由各服务卡片常驻展示，批量结果不再夹带链接
      setSnack({ open: true, msg: "全部启动 " + summarize(r), severity: "success" });
      // 只收敛后端报告成功的服务（装都没装的等不到，白耗超时）
      const okIds = r.filter((x) => x.ok).map((x) => x.id);
      if (okIds.length > 0) await settleBulk("running", okIds);
      refreshAll({ envForce: true });
    } catch (e) {
      setSnack({ open: true, msg: "启动失败：" + (e as Error).message, severity: "error" });
    } finally {
      setBulkBusy(null);
    }
  };

  const stopAll = async () => {
    setBulkBusy("stop");
    setConfirmStop(false);
    try {
      const r = await api.stopAll();
      setSnack({ open: true, msg: "全部停止 " + summarize(r), severity: "success" });
      const okIds = r.filter((x) => x.ok).map((x) => x.id);
      if (okIds.length > 0) await settleBulk("stopped", okIds);
      refreshAll({ envForce: true });
    } catch (e) {
      setSnack({ open: true, msg: "停止失败：" + (e as Error).message, severity: "error" });
    } finally {
      setBulkBusy(null);
    }
  };

  if (loading && services.length === 0) {
    return (
      <Box sx={{ display: "flex", justifyContent: "center", mt: 8 }}>
        <CircularProgress />
      </Box>
    );
  }

  const healthyCount = services.filter((s) => s.healthy).length;
  // 第三方依赖（VerneMQ/MinIO 等系统级中间件）与自研服务分组展示，语义区分
  const own = services.filter((s) => !s.thirdParty);
  const thirdParty = services.filter((s) => s.thirdParty);

  const cardGrid = (list: typeof services) => (
    <Grid container spacing={2}>
      {list.map((s) => (
        <Grid item xs={12} sm={6} md={4} key={s.id}>
          <ServiceCard s={s} env={envMap[s.id]} />
        </Grid>
      ))}
    </Grid>
  );

  return (
    <Stack spacing={3}>
      <PageHeader
        title="服务总览"
        description="运行状态、环境健康与部署就绪度一屏总览，异常项直达修复"
        actions={
          <>
            <Button variant="text" startIcon={<Refresh />} onClick={manualRefresh}>
              刷新
            </Button>
            <Button
              variant="text"
              color={pollingActive ? "success" : "inherit"}
              startIcon={live ? <Pause /> : <PlayArrow />}
              onClick={() => setLive((v) => !v)}
            >
              {pollingActive ? "实时中" : "实时"}
            </Button>
            <Button
              variant="outlined"
              onClick={startAll}
              disabled={bulkBusy !== null}
              startIcon={bulkBusy === "start" ? <CircularProgress size={14} color="inherit" /> : <PlayArrow />}
            >
              全部启动
            </Button>
            <Button
              size="small"
              variant="outlined"
              sx={{ minWidth: 36, px: 1 }}
              onClick={(e) => setMoreMenu(e.currentTarget)}
              aria-label="更多操作"
            >
              <MoreVert />
            </Button>
            <Menu anchorEl={moreMenu} open={!!moreMenu} onClose={() => setMoreMenu(null)}>
              <MenuItem
                onClick={() => {
                  setMoreMenu(null);
                  setConfirmStop(true);
                }}
              >
                全部停止（危险）
              </MenuItem>
            </Menu>
            <Button
              variant="contained"
              onClick={diagnosis}
              disabled={diagnosing}
              startIcon={diagnosing ? <CircularProgress size={14} color="inherit" /> : undefined}
            >
              一键诊断
            </Button>
          </>
        }
      />

      {/* 聚合数字：图标锚点 + 大数字，一眼看到全局健康度 */}
      <Grid container spacing={2}>
        <Grid item xs={6} sm={3}>
          <StatCard label="部署就绪" icon={<DnsOutlined fontSize="small" />}>
            <Typography variant="h5" sx={{ fontFamily: MONO_STACK, fontVariantNumeric: "tabular-nums", fontWeight: 800, lineHeight: 1.15 }}>
              {services.filter((s) => s.installed).length}
              <Typography component="span" variant="body2" color="text.secondary" sx={{ ml: 0.5 }}>
                / {services.length}
              </Typography>
            </Typography>
          </StatCard>
        </Grid>
        <Grid item xs={6} sm={3}>
          <StatCard label="运行中" icon={<PlayArrow fontSize="small" />}>
            <Typography
              variant="h5"
              sx={{ fontFamily: MONO_STACK, fontVariantNumeric: "tabular-nums", fontWeight: 800, lineHeight: 1.15 }}
              color={services.filter((s) => s.running).length > 0 ? "primary.main" : "text.secondary"}
            >
              {services.filter((s) => s.running).length}
            </Typography>
          </StatCard>
        </Grid>
        <Grid item xs={6} sm={3}>
          <StatCard label="健康" icon={<HealthAndSafety fontSize="small" />}>
            <Typography
              variant="h5"
              sx={{ fontFamily: MONO_STACK, fontVariantNumeric: "tabular-nums", fontWeight: 800, lineHeight: 1.15 }}
              color={healthyCount === services.length && services.length > 0 ? "primary.main" : "warning.main"}
            >
              {healthyCount}
            </Typography>
          </StatCard>
        </Grid>
        <Grid item xs={6} sm={3}>
          <StatCard label="上次更新" icon={<Update fontSize="small" />}>
            <Typography
              variant="body2"
              sx={{ fontFamily: MONO_STACK, fontVariantNumeric: "tabular-nums", fontWeight: 700, fontSize: "1.05rem", lineHeight: 1.3 }}
            >
              {lastUpdate ? lastUpdate.toLocaleTimeString("zh-CN") : "—"}
            </Typography>
            <Typography variant="caption" color="text.secondary" sx={{ display: "block" }}>
              实时刷新{pollingActive ? "中" : "已暂停"}
            </Typography>
          </StatCard>
        </Grid>
      </Grid>

      {!bootstrapped ? (
        <Card variant="outlined" sx={{ p: 2.5 }}>
          <Stack direction="row" spacing={1.5} alignItems="center">
            <CircularProgress size={16} />
            <Typography variant="body2" color="text.secondary">
              正在检测服务状态与环境…
            </Typography>
          </Stack>
        </Card>
      ) : (
        <ReadinessCard
          services={services}
          envMap={envMap}
          onStartService={(id) =>
            void api
              .start(id)
              .then(() => refreshServices([id]))
              // 启动 = 显式事件：局部重探该服务环境（依赖本服务的卡片同步，
              // 后端自动扩展），不全量刷新
              .then(() => { void useOpsStore.getState().refreshEnvFor([id]); })
              .then(() => {
                // 访问地址由服务卡片常驻展示，成功提示不再夹带链接
                setSnack({ open: true, msg: "启动完成", severity: "success" });
              })
              .catch((e) => setSnack({ open: true, msg: "启动失败：" + (e as Error).message, severity: "error" }))
          }
        />
      )}

      {error && <Alert severity="error">{error}（请确认运维后端已在 127.0.0.1:18721 运行）</Alert>}

      {Object.values(envMap).some((r) => r.overall === "fail" || r.overall === "warn") && (
        <Alert severity="warning">
          部分服务的运行环境存在缺失，启动 / 构建可能失败。请进入「修复中心」按修复建议自行补齐依赖。
        </Alert>
      )}

      <SectionHeader title="自研服务" count={own.length} />
      {cardGrid(own)}

      {thirdParty.length > 0 && (
        <>
          <SectionHeader title="第三方依赖（系统级中间件 · 只检测不托管）" count={thirdParty.length} />
          {cardGrid(thirdParty)}
        </>
      )}

      <Snackbar
        open={snack.open}
        autoHideDuration={snack.msg.length > 45 ? 12000 : 4000}
        onClose={() => setSnack((s) => ({ ...s, open: false }))}
        anchorOrigin={{ vertical: "bottom", horizontal: "center" }}
      >
        <Alert
          severity={snack.severity}
          variant="filled"
          onClose={() => setSnack((s) => ({ ...s, open: false }))}
        >
          <LinkifiedText text={snack.msg} />
        </Alert>
      </Snackbar>

      <Dialog open={confirmStop} onClose={() => setConfirmStop(false)} maxWidth="xs" fullWidth>
        <DialogTitle>全部停止</DialogTitle>
        <DialogContent>
          <Typography variant="body2">
            确定停止所有服务？将按依赖逆序依次停止，进行中的请求会中断。
          </Typography>
        </DialogContent>
        <DialogActions>
          <Button onClick={() => setConfirmStop(false)}>取消</Button>
          <Button variant="contained" color="warning" onClick={stopAll} disabled={bulkBusy !== null}>
            全部停止
          </Button>
        </DialogActions>
      </Dialog>

      <Dialog open={diag !== null} onClose={() => setDiag(null)} maxWidth="sm" fullWidth>
        <DialogTitle sx={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
          诊断结果
          <IconButton size="small" onClick={() => setDiag(null)} aria-label="关闭">
            <Close fontSize="small" />
          </IconButton>
        </DialogTitle>
        <DialogContent dividers>
          {diag && (
            <Stack spacing={1.5}>
              {diag.envs.length > 0 && (
                <Box>
                  <Typography variant="overline" color="text.secondary">
                    环境概览
                  </Typography>
                  <Stack direction="row" spacing={1} flexWrap="wrap" useFlexGap>
                    {diag.envs.map((e) => (
                      <Chip
                        key={e.id}
                        size="small"
                        variant="outlined"
                        label={`${e.name}：${
                          e.overall === "pass" ? "满足" : e.overall === "warn" ? "警告" : e.overall === "waiting" ? "等待上游" : "缺失"
                        }`}
                        color={
                          e.overall === "pass" ? "success" : e.overall === "warn" ? "warning" : e.overall === "waiting" ? "info" : "error"
                        }
                      />
                    ))}
                  </Stack>
                </Box>
              )}
              {diag.findings.length === 0 ? (
                <Alert severity="success">未发现明显异常。</Alert>
              ) : (
                diag.findings.map((f, i) => (
                  <Alert
                    key={i}
                    severity={f.severity === "critical" ? "error" : f.severity === "warning" ? "warning" : "info"}
                    icon={false}
                  >
                    <Stack direction="row" spacing={1} alignItems="center">
                      <Chip size="small" label={f.severity} />
                      <Typography variant="subtitle2">{f.service}</Typography>
                    </Stack>
                    <Typography variant="body2" sx={{ mt: 0.5 }}>
                      {f.message}
                    </Typography>
                    {f.fixHint && (
                      <Box
                        sx={{
                          mt: 1,
                          display: "flex",
                          alignItems: "center",
                          gap: 1,
                          bgcolor: "action.hover",
                          borderRadius: 1,
                          px: 1,
                          py: 0.5,
                        }}
                      >
                        <Typography
                          component="code"
                          variant="caption"
                          sx={{ flexGrow: 1, fontFamily: MONO_STACK, wordBreak: "break-all" }}
                        >
                          {f.fixHint}
                        </Typography>
                        <IconButton size="small" onClick={() => copyText(f.fixHint as string)} aria-label="复制修复命令">
                          <ContentCopy fontSize="small" />
                        </IconButton>
                      </Box>
                    )}
                  </Alert>
                ))
              )}
              {diag.llmSummary && (
                <Box sx={{ mt: 1 }}>
                  <Divider sx={{ mb: 1 }} />
                  <Typography variant="subtitle2" gutterBottom>
                    AI 分析
                  </Typography>
                  <Typography variant="body2" sx={{ whiteSpace: "pre-wrap" }}>
                    {diag.llmSummary}
                  </Typography>
                </Box>
              )}
              {!diag.llmSummary && diag.llmNote && (
                <Typography variant="caption" color="text.secondary">
                  {diag.llmNote}
                </Typography>
              )}
            </Stack>
          )}
        </DialogContent>
        <DialogActions>
          <Button startIcon={<Download />} onClick={exportDiagnosis} disabled={!diag}>
            导出报告
          </Button>
          <Button onClick={() => setDiag(null)}>关闭</Button>
        </DialogActions>
      </Dialog>
    </Stack>
  );
}
