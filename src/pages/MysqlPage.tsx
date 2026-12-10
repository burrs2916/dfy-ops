import { useEffect } from "react";
import { Box, Stack } from "@mui/material";
import MySQLOps from "./MySQLOps";
import { PageHeader } from "../components/PageHeader";
import { useOpsStore } from "../store";

/**
 * MySQL 管理（v0.2.46 从运维中心子页签升为顶级入口）。
 * 安装痕迹吃全局缓存（与修复中心同一份探测结果）：首次进入探一次，
 * 切页返回零重探；null = 探测中：避免探测返回前误闪「未安装」引导。
 */
export default function MysqlPage() {
  const installed = useOpsStore((s) => s.installed);
  const probeInstalled = useOpsStore((s) => s.probeInstalled);
  const probeFailed = useOpsStore((s) => s.installedProbeFailed);
  useEffect(() => {
    void probeInstalled(); // 首次才真探，已探过直接复用缓存
  }, [probeInstalled]);
  const mysql = installed.find((t) => t.target === "mysql");
  // 探测失败不阻塞：按已安装处理，页面自身会报连接错误
  const mysqlInstalled = mysql ? mysql.serviceInstalled : probeFailed ? true : null;

  return (
    <Stack spacing={2} sx={{ height: "100%", minHeight: 0 }}>
      <PageHeader
        title="MySQL 管理"
        description="库表浏览与维护、SQL 控制台、用户权限、导入备份——本机 MySQL 的日常运维工作台"
      />
      <Box sx={{ flex: 1, minHeight: 0 }}>
        <MySQLOps active mysqlInstalled={mysqlInstalled} />
      </Box>
    </Stack>
  );
}
