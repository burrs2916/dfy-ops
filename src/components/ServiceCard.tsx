import { useState } from "react";
import {
  Alert,
  Button,
  Card,
  CardContent,
  Chip,
  CircularProgress,
  IconButton,
  Snackbar,
  Stack,
  Tooltip,
  Typography,
} from "@mui/material";
import { PlayArrow, Dns, Radar, Refresh, Replay, Stop } from "@mui/icons-material";
import { useNavigate } from "react-router-dom";
import { api } from "../api";
import { AccessLinks } from "./AccessLinks";
import { LinkifiedText } from "./LinkifiedText";
import { useOpsStore } from "../store";
import type { CheckStatus, ServiceEnvReport, ServiceStatus } from "../types";
import { StatusBadge } from "./StatusBadge";
import { ServiceDiscoveryDialog } from "./ServiceDiscoveryDialog";
const KIND_LABEL: Record<string, string> = {
  vertx: "Vert.x",
  vue_spa: "Vue3",
  angular_spa: "Angular",
  rust_bin: "Rust",
  tauri_app: "Tauri",
  mqtt_broker: "MQTT",
  object_storage: "S3存储",
};

function envChip(env?: ServiceEnvReport) {
  if (!env) return null;
  const issue = env.items.filter((it) => it.status === "fail" || it.status === "warn").length;
  const map: Record<CheckStatus, { label: string; color: "success" | "warning" | "error" | "info" }> = {
    pass: { label: "环境满足", color: "success" },
    warn: { label: `环境警告 ${issue}`, color: "warning" },
    fail: { label: `环境缺失 ${issue}`, color: "error" },
    waiting: { label: "等待上游", color: "info" },
  };
  const m = map[env.overall];
  return <Chip size="small" label={m.label} color={m.color} variant="outlined" />;
}

export function ServiceCard({ s, env }: { s: ServiceStatus; env?: ServiceEnvReport }) {
  const navigate = useNavigate();
  const refreshServices = useOpsStore((st) => st.refreshServices);
  const refreshEnvFor = useOpsStore((st) => st.refreshEnvFor);
  const settleService = useOpsStore((st) => st.settleService);
  const [busy, setBusy] = useState(false);
  const [reloading, setReloading] = useState(false);
  const [errMsg, setErrMsg] = useState<string | null>(null);
  const [infoMsg, setInfoMsg] = useState<string | null>(null);
  const [discovering, setDiscovering] = useState(false);

  // 卡片级快捷操作：执行期间禁点，完成后刷新本服务 + 其依赖（启动会级联
  // 拉起 dependsOn），并追加一次全量环境重检——启停是显式事件，依赖本服务
  // 的其他卡片必须同步翻绿/翻红；此后无事件不自动重探（切页零开销）。
  const act = async (label: string, fn: () => Promise<unknown>) => {
    setBusy(true);
    setErrMsg(null);
    setInfoMsg(null);
    try {
      await fn();
      // 访问地址改为卡片常驻展示，成功提示不再夹带链接
      if (label === "启动" || label === "重启") {
        setInfoMsg(`${label}成功`);
      }
      // 动作返回 ≠ 状态已翻：进程真正起来/退出有延迟（服务启动、kill 传播），
      // 立即探测一次常拿到旧状态 → 按钮不翻。收敛轮询直到期望态达成；
      // 期间 busy 保持、按钮禁点，状态一翻 UI 立即跟随
      await settleService(s.id, label === "停止" ? "stopped" : "running");
      await refreshServices([s.id, ...s.dependsOn]);
      // 启停 = 状态更新：局部重探本服务环境（后端自动扩展依赖它的目标）
      void refreshEnvFor([s.id]);
    } catch (e) {
      setErrMsg(`${label}失败：${e instanceof Error ? e.message : String(e)}`);
    } finally {
      setBusy(false);
    }
  };

  // 单服务状态刷新：只探测本服务（状态 + 环境），秒级返回
  const reload = async () => {
    setReloading(true);
    await refreshServices([s.id]);
    setReloading(false);
  };

  // 卡片整体可点击跳转详情。不能用 CardActionArea——它渲染成 <button>，
  // 卡片内的启停 IconButton 也是 <button>，会触发
  // validateDOMNesting: <button> cannot appear as a descendant of <button>。
  return (
    <Card
      variant="outlined"
      sx={{
        height: "100%",
        cursor: "pointer",
        transition: "transform .18s ease, box-shadow .18s ease, border-color .18s ease",
        "&:hover": {
          transform: "translateY(-2px)",
          boxShadow: "0 4px 12px rgba(30, 63, 102, 0.12)",
          borderColor: "rgba(30, 63, 102, 0.45)",
        },
      }}
      onClick={() => navigate(`/service/${s.id}`)}
    >
      <CardContent sx={{ height: "100%", "&:last-child": { pb: 2 } }}>
          <Stack direction="row" justifyContent="space-between" alignItems="center">
            <Typography variant="subtitle1" sx={{ fontWeight: 700 }}>
              {s.name}
            </Typography>
            <Chip size="small" label={KIND_LABEL[s.kind] ?? s.kind} />
          </Stack>
          <Typography
            variant="body2"
            color="text.secondary"
            sx={{
              mt: 1,
              display: "-webkit-box",
              WebkitLineClamp: 2,
              WebkitBoxOrient: "vertical",
              overflow: "hidden",
              minHeight: 40,
            }}
          >
            {s.description}
          </Typography>
          <Stack
            direction="row"
            justifyContent="space-between"
            alignItems="center"
            sx={{ mt: 2 }}
            flexWrap="wrap"
          >
            <Stack direction="row" spacing={1} alignItems="center" flexWrap="wrap" useFlexGap>
              <StatusBadge
                running={s.running}
                healthy={s.healthy}
                runState={s.runState}
                installed={s.installed}
              />
              {envChip(env)}
              {s.ports.length > 0 && (
                <Typography variant="caption" color="text.secondary">
                  端口 {s.ports.join(", ")}
                </Typography>
              )}
            </Stack>
            {/* 快捷操作：阻止冒泡，避免误触卡片跳转。
                第三方依赖（VerneMQ/MinIO/Redis）由系统服务/虚拟机管理，平台只检测不托管
                → 无启停按钮；「先设置、后检测」：待配置态显示显式配置按钮引导完成设置。
                静态托管（dfy-ui）无进程可启停 → 同样隐藏启停，仅保留刷新 */}
            {s.thirdParty || s.staticSite ? (
              <Stack
                direction="row"
                spacing={0.25}
                alignItems="center"
                onClick={(e) => e.stopPropagation()}
                sx={{ flexShrink: 0 }}
              >
                {s.thirdParty &&
                  (s.runState === "needs-config" ? (
                  <Tooltip title="服务部署在虚拟机/远程主机：去「远程部署」配置地址">
                    <Button
                      size="small"
                      variant="contained"
                      color="warning"
                      startIcon={<Dns fontSize="small" />}
                      onClick={() => navigate("/deploy")}
                      sx={{ mr: 0.5, whiteSpace: "nowrap" }}
                    >
                      配置部署
                    </Button>
                  </Tooltip>
                ) : (
                  <Tooltip title="服务发现：扫描网段定位本服务的远程地址">
                    <IconButton size="small" onClick={() => setDiscovering(true)}>
                      <Radar fontSize="small" />
                    </IconButton>
                  </Tooltip>
                ))}
                <Tooltip title="刷新此服务状态">
                  <span>
                    <IconButton size="small" onClick={reload} disabled={reloading || busy}>
                      {reloading ? (
                        <CircularProgress size={14} />
                      ) : (
                        <Refresh fontSize="small" />
                      )}
                    </IconButton>
                  </span>
                </Tooltip>
              </Stack>
            ) : (
              <Stack
                direction="row"
                spacing={0.25}
                alignItems="center"
                onClick={(e) => e.stopPropagation()}
                sx={{ flexShrink: 0 }}
              >
                {busy ? (
                  <CircularProgress size={16} sx={{ m: 0.5 }} />
                ) : !s.running ? (
                  <Tooltip title="启动">
                    <IconButton size="small" onClick={() => act("启动", () => api.start(s.id))}>
                      <PlayArrow fontSize="small" />
                    </IconButton>
                  </Tooltip>
                ) : (
                  <>
                    <Tooltip title="重启">
                      <IconButton size="small" onClick={() => act("重启", () => api.restart(s.id))}>
                        <Replay fontSize="small" />
                      </IconButton>
                    </Tooltip>
                    <Tooltip title="停止">
                      <IconButton size="small" onClick={() => act("停止", () => api.stop(s.id))}>
                        <Stop fontSize="small" />
                      </IconButton>
                    </Tooltip>
                  </>
                )}
                {/* 单服务刷新：只重探本服务，替代全量轮询 */}
                <Tooltip title="刷新此服务状态">
                  <span>
                    <IconButton size="small" onClick={reload} disabled={reloading || busy}>
                      {reloading ? (
                        <CircularProgress size={14} />
                      ) : (
                        <Refresh fontSize="small" />
                      )}
                    </IconButton>
                  </span>
                </Tooltip>
              </Stack>
            )}
          </Stack>
          {/* 常驻访问地址：运行中直接摆在卡片上，点击即开；停止/未安装不渲染 */}
          <AccessLinks id={s.id} opts={{ kind: s.kind, ports: s.ports, remote: s.remoteEndpoint }} running={s.running} />
          {errMsg && (
            <Typography variant="caption" color="error" sx={{ display: "block", mt: 0.5 }}>
              {errMsg}
            </Typography>
          )}
        </CardContent>
      <Snackbar
        open={!!infoMsg}
        autoHideDuration={10000}
        onClose={() => setInfoMsg(null)}
        anchorOrigin={{ vertical: "bottom", horizontal: "center" }}
      >
        <Alert severity="success" variant="filled" onClose={() => setInfoMsg(null)}>
          {infoMsg && <LinkifiedText text={infoMsg} />}
        </Alert>
      </Snackbar>
      <ServiceDiscoveryDialog
        open={discovering}
        onClose={() => setDiscovering(false)}
        targets={[s.id]}
        onAdopted={() => void reload()}
      />
    </Card>
  );
}
