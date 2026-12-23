import type { ProviderState, ProviderSyncReport } from "../types";

export type Notice = { kind: "success" | "warning" | "error"; title: string; detail?: string };

export function errorText(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function completed(title: string, warnings: string[] = [], report?: ProviderSyncReport): Notice {
  const notes = [...new Set([...(report?.warnings ?? []), ...warnings].filter(Boolean))];
  const details = [...notes];
  if (report?.projectStateUpdated) details.push("本地项目已同步");
  if (report?.rolloutFilesUpdated) details.push(`已更新 ${report.rolloutFilesUpdated} 个会话文件`);
  if (report?.sqliteRowsUpdated) details.push(`已更新 ${report.sqliteRowsUpdated} 条会话索引`);
  if (notes.length && report?.backupPath) details.push(`本次备份：${report.backupPath}`);
  return { kind: notes.length ? "warning" : "success", title, detail: details.join("\n") };
}

// Once the command has committed, a failed view refresh cannot undo the change.
export async function afterCommit(
  refresh: () => Promise<ProviderState>,
  title: string,
  report?: ProviderSyncReport,
  warnings: string[] = [],
): Promise<Notice> {
  let state: ProviderState;
  try {
    state = await refresh();
  } catch (error) {
    return completed(title, [...warnings, `界面列表未能刷新，显示的状态可能已过时。请重新打开 CSwitch。\n${errorText(error)}`], report);
  }
  return completed(title, [...warnings, ...state.warnings], report);
}
