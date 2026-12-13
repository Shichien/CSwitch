import {
  AlertCircle,
  Check,
  Crown,
  Gem,
  Route,
  Sparkles,
  BadgeCheck,
  CircleUserRound,
  LoaderCircle,
  LogIn,
  ListPlus,
  Plus,
  KeyRound,
  RefreshCw,
  Trash2,
} from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { OperationNotice } from "./components/OperationNotice";
import { afterCommit, completed, errorText, type Notice } from "./lib/notices";
import { ConfirmDialog } from "./components/ConfirmDialog";
import { ProviderCard, type ProviderUsageView } from "./components/ProviderCard";
import { ProviderDialog } from "./components/ProviderDialog";
import { cswitchApi } from "./lib/api";
import { mergeOfficialUsage, mergeProviderUsage, resetTimeLabel, updatedLabel, type UsageView } from "./lib/usage";
import { useNow } from "./lib/useNow";
import type {
  OfficialAccountSummary,
  OfficialAccountUsage,
  OperationProgress,
  ProviderDraft,
  ProviderState,
  ProviderSummary,
  ProviderSyncReport,
  ProviderUsage,
  SavedProvider,
} from "./types";

const EMPTY_STATE: ProviderState = {
  warnings: [],
  providers: [],
  officialAccounts: [],
  activeProviderId: null,
  officialActive: false,
  keepOfficialAuth: false,
  officialAuthAvailable: false,
};

type BusyAction = "load" | "official" | "save" | "route" | "delete" | "keep-auth" | string | null;
type OfficialUsageView = UsageView<OfficialAccountUsage>;

function unavailableUsage(accountId: string, message: string): OfficialAccountUsage {
  return {
    accountId,
    health: "unknown",
    plan: null,
    windows: [],
    credits: null,
    message,
    queriedAt: Date.now(),
  };
}

function unavailableProviderUsage(providerId: string, message: string): ProviderUsage {
  return {
    providerId,
    status: "unknown",
    system: null,
    balance: null,
    total: null,
    used: null,
    unit: null,
    unlimited: false,
    plan: null,
    message,
    queriedAt: Date.now(),
  };
}

const plans: Record<string, { label: string; icon: typeof Gem }> = {
  plus: { label: "Plus", icon: Sparkles },
  pro: { label: "Pro", icon: Gem },
  prolite: { label: "Pro Lite", icon: Gem },
  promax: { label: "Pro Max", icon: Crown },
  max: { label: "Max", icon: Crown },
  free: { label: "Free", icon: BadgeCheck },
  team: { label: "Team", icon: BadgeCheck },
  business: { label: "Business", icon: BadgeCheck },
  enterprise: { label: "Enterprise", icon: BadgeCheck },
};

function PlanBadge({ plan }: { plan: string }) {
  const key = plan.toLowerCase().replace(/[\s_-]+/g, "");
  const { label, icon: Icon } = plans[key] ?? { label: plan, icon: BadgeCheck };
  return (
    <span className="plan-badge" data-plan={key}>
      <Icon size={12} aria-hidden="true" />
      {label}
    </span>
  );
}

function OfficialUsagePanel({
  account,
  usage,
  disabled,
  onRefresh,
  onReauth,
}: {
  account: OfficialAccountSummary;
  usage: OfficialUsageView | undefined;
  disabled: boolean;
  onRefresh: () => void;
  onReauth: () => void;
}) {
  const now = useNow();
  if (!usage || (usage.checking && !usage.data)) {
    return (
      <div className="account-status checking" aria-live="polite">
        <LoaderCircle className="spinner" size={13} />
        <span>正在查询额度</span>
      </div>
    );
  }
  const data = usage.data;
  if (!data) return null;
  if (data.health === "reauth_required") {
    return (
      <button className="account-status expired" type="button" disabled={disabled} onClick={onReauth}>
        <AlertCircle size={14} />
        <span><strong>登录已失效</strong>　点击重新登录此账号</span>
      </button>
    );
  }
  if (data.health === "unknown") {
    return (
      <div className="account-status unavailable" title={data.message ?? undefined}>
        <AlertCircle size={14} />
        <span>{data.message ?? "额度暂时无法查询"}</span>
        <button className="quota-refresh" type="button" disabled={disabled || usage.checking}
          aria-label={`重新查询 ${account.label} 的额度`} onClick={onRefresh}>
          <RefreshCw className={usage.checking ? "spinner" : ""} size={13} />
        </button>
      </div>
    );
  }
  return (
    <div className="account-quota">
      <button className="quota-refresh account-quota-refresh" type="button"
        disabled={disabled || usage.checking}
        aria-label={`刷新 ${account.label} 的额度`} onClick={onRefresh}>
        <RefreshCw className={usage.checking ? "spinner" : ""} size={13} />
      </button>
      {data.windows.length > 0 ? (
        <div className="quota-windows">
          {data.windows.map((window, index) => {
            const remaining = Math.max(0, Math.min(100, 100 - window.usedPercent));
            const reset = resetTimeLabel(window.resetAt, now);
            return (
              <div className="quota-line" key={`${window.name}-${window.windowSeconds ?? index}`}
                title={[remaining <= 10 ? "额度不足" : remaining <= 30 ? "额度偏低" : null, reset].filter(Boolean).join(" · ") || undefined}>
                <span className="quota-name">{window.name}{remaining <= 30 && (
                    <AlertCircle size={12} role="img" aria-label={remaining <= 10 ? "额度不足" : "额度偏低"} />
                  )}</span>
                <div className="quota-track" aria-hidden="true">
                  <span className={remaining <= 10 ? "low" : remaining <= 30 ? "medium" : ""}
                    style={{ width: `${remaining}%` }} />
                </div>
                <strong className={remaining <= 10 ? "low" : remaining <= 30 ? "medium" : ""}>
                  {Math.round(remaining)}%
                </strong>
                {reset && <span className="sr-only">{reset}</span>}
              </div>
            );
          })}
        </div>
      ) : (
        <span className="quota-empty">官方接口未返回限额窗口</span>
      )}
      <span className={`quota-update${usage.refreshError ? " stale" : ""}`} title={usage.refreshError ?? undefined} role={usage.refreshError ? "status" : undefined}>
        {usage.refreshError ? "更新失败 · " : usage.checking ? "正在更新 · " : ""}{updatedLabel(data.queriedAt, now)}
        {usage.refreshError && " · 显示上次额度"}
      </span>
      {data.message && <span className="quota-message">{data.message}</span>}
    </div>
  );
}

function App() {
  const [state, setState] = useState<ProviderState>(EMPTY_STATE);
  const [busy, setBusy] = useState<BusyAction>("load");
  const [notice, setNotice] = useState<Notice | null>(null);
  const [addMenuOpen, setAddMenuOpen] = useState(false);
  const addMenuRef = useRef<HTMLDivElement>(null);
  const [providerDialogOpen, setProviderDialogOpen] = useState(false);
  const [editingProvider, setEditingProvider] = useState<ProviderSummary | null>(null);
  const [routingProvider, setRoutingProvider] = useState<ProviderSummary | null>(null);
  const [deletingProvider, setDeletingProvider] = useState<ProviderSummary | null>(null);
  const [deletingAccount, setDeletingAccount] = useState<OfficialAccountSummary | null>(null);
  const [progress, setProgress] = useState<OperationProgress | null>(null);
  const [officialUsage, setOfficialUsage] = useState<Record<string, OfficialUsageView>>({});
  const [providerUsage, setProviderUsage] = useState<Record<string, ProviderUsageView>>({});
  const [usageEpoch, setUsageEpoch] = useState(0);
  const [providerUsageEpoch, setProviderUsageEpoch] = useState(0);
  const shellRef = useRef<HTMLDivElement>(null);
  const initialWindowFitted = useRef(false);
  const officialCancelled = useRef(false);
  const inFlight = useRef(false);
  const usageGeneration = useRef(0);
  const usageRequestVersions = useRef<Record<string, number>>({});
  const lastUsageCheck = useRef(0);
  const providerUsageGeneration = useRef(0);
  const providerUsageRequestVersions = useRef<Record<string, number>>({});
  const lastProviderUsageCheck = useRef(0);
  const beginAction = () => {
    if (inFlight.current || busy || progress) return false;
    setNotice(null);
    inFlight.current = true;
    return true;
  };

  useEffect(() => {
    if (notice?.kind !== "success") return;
    const timer = window.setTimeout(() => setNotice(null), 4000);
    return () => window.clearTimeout(timer);
  }, [notice]);

  const showError = useCallback((title: string, error: unknown) => {
    setNotice({ kind: "error", title, detail: errorText(error) });
  }, []);

  const refresh = useCallback(async () => {
    const next = await cswitchApi.listProviders();
    setState(next);
    return next;
  }, []);

  const finish = useCallback(async (title: string, report?: ProviderSyncReport) => {
    setNotice(await afterCommit(refresh, title, report));
  }, [refresh]);

  const queryOfficialUsage = useCallback(async (accountId: string) => {
    const requestVersion = (usageRequestVersions.current[accountId] ?? 0) + 1;
    usageRequestVersions.current[accountId] = requestVersion;
    setOfficialUsage((current) => ({
      ...current,
      [accountId]: { ...current[accountId], checking: true, data: current[accountId]?.data ?? null },
    }));
    try {
      const data = await cswitchApi.queryOfficialAccountUsage(accountId);
      if (usageRequestVersions.current[accountId] !== requestVersion) return;
      setOfficialUsage((current) => ({ ...current, [accountId]: mergeOfficialUsage(current[accountId], data) }));
    } catch (error) {
      if (usageRequestVersions.current[accountId] !== requestVersion) return;
      setOfficialUsage((current) => ({
        ...current,
        [accountId]: mergeOfficialUsage(current[accountId], unavailableUsage(accountId, errorText(error))),
      }));
    }
  }, []);

  const queryProviderBalance = useCallback(async (providerId: string) => {
    const requestVersion = (providerUsageRequestVersions.current[providerId] ?? 0) + 1;
    providerUsageRequestVersions.current[providerId] = requestVersion;
    setProviderUsage((current) => ({
      ...current,
      [providerId]: { ...current[providerId], checking: true, data: current[providerId]?.data ?? null },
    }));
    try {
      const data = await cswitchApi.queryProviderUsage(providerId);
      if (providerUsageRequestVersions.current[providerId] !== requestVersion) return;
      setProviderUsage((current) => ({
        ...current,
        [providerId]: mergeProviderUsage(current[providerId], data),
      }));
    } catch (error) {
      if (providerUsageRequestVersions.current[providerId] !== requestVersion) return;
      setProviderUsage((current) => ({
        ...current,
        [providerId]: mergeProviderUsage(current[providerId], unavailableProviderUsage(providerId, errorText(error))),
      }));
    }
  }, []);

  const isLoading = busy === "load";
  const locked = Boolean(busy) || Boolean(progress);
  const hasDialog = providerDialogOpen || Boolean(routingProvider) || Boolean(deletingProvider)
    || Boolean(deletingAccount) || Boolean(progress);
  const officialAccountKey = state.officialAccounts.map((account) => account.id).join(",");
  const providerUsageKey = state.providers
    .map((provider) => `${provider.id}:${provider.apiUrl}:${provider.hasApiKey}`)
    .join(",");

  const refreshAccountUsage = useCallback((accountId: string) => {
    lastUsageCheck.current = Date.now();
    void queryOfficialUsage(accountId);
  }, [queryOfficialUsage]);

  const refreshProviderUsage = useCallback((providerId: string) => {
    lastProviderUsageCheck.current = Date.now();
    void queryProviderBalance(providerId);
  }, [queryProviderBalance]);

  useEffect(() => {
    let active = true;
    cswitchApi
      .listProviders()
      .then((next) => {
        if (!active) return;
        setState(next);
        if (next.warnings.length) setNotice(completed("供应商列表已加载，有事项需要处理", next.warnings));
      })
      .catch((error) => {
        if (active) showError("无法加载供应商列表", error);
      })
      .finally(() => {
        if (active) setBusy(null);
      });
    return () => {
      active = false;
    };
  }, [showError]);

  useEffect(() => {
    let disposed = false;
    let unlistenProgress: (() => void) | undefined;
    let unlistenChanged: (() => void) | undefined;
    let unlistenError: (() => void) | undefined;
    void cswitchApi.onProgress((next) => {
      if (next.operation === "keep-auth") return;
      if (next.operation === "official" && officialCancelled.current) {
        if (next.done && !inFlight.current) setBusy(null);
        return;
      }
      setProgress(next.done ? null : next);
      if (!inFlight.current) {
        if (next.done) setBusy(null);
        else if (next.operation) setBusy(next.operation);
      }
    }).then((fn) => {
      if (disposed) fn(); else unlistenProgress = fn;
    });
    void cswitchApi.onProvidersChanged((report) => {
      if (inFlight.current || disposed) return;
      if (report) {
        void finish("托盘切换已完成", report);
      } else {
        void refresh().then((next) => {
          if (next.warnings.length) setNotice(completed("供应商列表已更新", next.warnings));
        }).catch((error) => showError("无法刷新供应商列表", error));
      }
    }).then((fn) => {
      if (disposed) fn(); else unlistenChanged = fn;
    });
    void cswitchApi.onOperationError((message) => {
      showError("托盘操作未完成", message);
    }).then((fn) => {
      if (disposed) fn(); else unlistenError = fn;
    });
    return () => {
      disposed = true;
      unlistenProgress?.();
      unlistenChanged?.();
      unlistenError?.();
    };
  }, [finish, refresh, showError]);

  useEffect(() => {
    if (isLoading) return;
    const accounts = state.officialAccounts;
    const accountIds = new Set(accounts.map((account) => account.id));
    for (const id of Object.keys(usageRequestVersions.current)) {
      if (!accountIds.has(id)) delete usageRequestVersions.current[id];
    }
    setOfficialUsage((current) => Object.fromEntries(
      Object.entries(current).filter(([id]) => accountIds.has(id)),
    ));
    if (accounts.length === 0) return;
    const generation = ++usageGeneration.current;
    lastUsageCheck.current = Date.now();
    void (async () => {
      for (const account of accounts) {
        if (usageGeneration.current !== generation) return;
        await queryOfficialUsage(account.id);
      }
    })();
    return () => {
      if (usageGeneration.current === generation) usageGeneration.current += 1;
    };
  }, [isLoading, officialAccountKey, queryOfficialUsage, usageEpoch]);

  useEffect(() => {
    if (isLoading) return;
    const providers = state.providers.filter((provider) => provider.hasApiKey);
    const providerIds = new Set(providers.map((provider) => provider.id));
    for (const id of Object.keys(providerUsageRequestVersions.current)) {
      if (!providerIds.has(id)) delete providerUsageRequestVersions.current[id];
    }
    setProviderUsage((current) => Object.fromEntries(
      Object.entries(current).filter(([id]) => providerIds.has(id)),
    ));
    if (providers.length === 0) return;
    const generation = ++providerUsageGeneration.current;
    lastProviderUsageCheck.current = Date.now();
    void (async () => {
      for (const provider of providers) {
        if (providerUsageGeneration.current !== generation) return;
        await queryProviderBalance(provider.id);
      }
    })();
    return () => {
      if (providerUsageGeneration.current === generation) {
        providerUsageGeneration.current += 1;
      }
    };
  }, [isLoading, providerUsageEpoch, providerUsageKey, queryProviderBalance]);

  useEffect(() => {
    const onFocus = () => {
      if (Date.now() - lastUsageCheck.current >= 5 * 60_000) {
        setUsageEpoch((value) => value + 1);
      }
      if (Date.now() - lastProviderUsageCheck.current >= 5 * 60_000) {
        setProviderUsageEpoch((value) => value + 1);
      }
    };
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  }, []);

  const openAdd = () => {
    setAddMenuOpen(false);
    setEditingProvider(null);
    setProviderDialogOpen(true);
  };

  const openEdit = (provider: ProviderSummary) => {
    setEditingProvider(provider);
    setProviderDialogOpen(true);
  };

  const activate = async (provider: ProviderSummary) => {
    if (provider.protocol !== "openai_responses" && provider.routingMode !== "local") {
      setRoutingProvider(provider);
      return;
    }
    if (!beginAction()) return;
    setBusy(provider.id);
    setProgress({
      operation: "activate",
      title: `切换到 ${provider.name}`,
      stage: "准备切换",
      detail: "正在获取操作锁并恢复未完成的操作。",
      current: 0,
      total: 7,
      done: false,
    });
    try {
      const report = await cswitchApi.activateProvider(provider.id);
      await finish(`已切换到 ${provider.name}`, report);
    } catch (error) {
      showError(`未能切换到 ${provider.name}`, error);
    } finally {
      inFlight.current = false;
      setProgress(null);
      setBusy(null);
    }
  };

  const save = async (draft: ProviderDraft) => {
    if (!beginAction()) return;
    const wasActive = Boolean(editingProvider?.active);
    let saved = false;
    setBusy("save");
    setProgress({
      operation: "save",
      title: "保存供应商",
      stage: "验证供应商",
      detail: "正在探测上游协议并拉取模型目录，可能需要几秒。",
      current: 1,
      total: 2,
      done: false,
    });
    try {
      const result: SavedProvider = await cswitchApi.saveProvider(editingProvider?.id ?? null, draft);
      // A changed endpoint or key may represent a different balance/account.
      const id = result.provider.id;
      providerUsageRequestVersions.current[id] = (providerUsageRequestVersions.current[id] ?? 0) + 1;
      setProviderUsage((current) => {
        const next = { ...current };
        delete next[id];
        return next;
      });
      setProviderDialogOpen(false);
      setEditingProvider(null);
      saved = true;
      setProviderUsageEpoch((value) => value + 1);
      if (result.routingRequired) {
        setRoutingProvider(result.provider);
        await finish(`已保存 ${result.provider.name}`);
        return;
      }
      if (wasActive) {
        const report = await cswitchApi.activateProvider(result.provider.id);
        await finish(`已保存并重新应用 ${result.provider.name}`, report);
        return;
      }
      await finish(`已保存 ${result.provider.name}`);
    } catch (error) {
      showError(saved ? `已保存 ${draft.name}，但重新应用失败` : `未能保存 ${draft.name}`, error);
    } finally {
      inFlight.current = false;
      setProgress(null);
      setBusy(null);
    }
  };

  const enableRouting = async () => {
    if (!routingProvider || !beginAction()) return;
    const provider = routingProvider;
    let enabled = false;
    setBusy("route");
    setProgress({
      operation: "activate",
      title: `切换到 ${provider.name}`,
      stage: "启用本地路由",
      detail: "正在启用协议转换并切换供应商。",
      current: 0,
      total: 7,
      done: false,
    });
    try {
      await cswitchApi.enableProviderRouting(provider.id);
      enabled = true;
      setRoutingProvider(null);
      const report = await cswitchApi.activateProvider(provider.id);
      await finish(`已切换到 ${provider.name}`, report);
    } catch (error) {
      showError(enabled ? `路由已启用，但未能切换到 ${provider.name}` : `未能为 ${provider.name} 启用路由`, error);
    } finally {
      inFlight.current = false;
      setProgress(null);
      setBusy(null);
    }
  };

  const refreshModels = async (provider: ProviderSummary) => {
    if (!beginAction()) return;
    setBusy("models");
    try {
      const refreshed = await cswitchApi.refreshProviderModels(provider.id);
      setState(refreshed);
      const active = refreshed.activeProviderId === provider.id && !refreshed.warnings.length;
      const count = refreshed.providers.find((item) => item.id === provider.id)?.modelCount;
      const label = count === undefined ? "模型列表" : `${count} 个模型`;
      setNotice(completed(`${provider.name} 已刷新${label}${active ? "，重新打开 Codex 后生效" : ""}`, refreshed.warnings));
    } catch (error) {
      showError(`未能刷新 ${provider.name} 的模型列表`, error);
    } finally {
      inFlight.current = false;
      setBusy(null);
    }
  };

  const removeProvider = async () => {
    if (!deletingProvider || !beginAction()) return;
    setBusy("delete");
    try {
      await cswitchApi.deleteProvider(deletingProvider.id);
      setDeletingProvider(null);
      await finish(`已删除供应商 ${deletingProvider.name}`);
    } catch (error) {
      showError(`未能删除 ${deletingProvider.name}`, error);
    } finally {
      inFlight.current = false;
      setBusy(null);
    }
  };

  const removeAccount = async () => {
    if (!deletingAccount || !beginAction()) return;
    setBusy("delete-official");
    try {
      const report = await cswitchApi.deleteOfficialAccount(deletingAccount.id);
      setDeletingAccount(null);
      await finish(`已删除官方账号 ${deletingAccount.label}`, report);
    } catch (error) {
      // Keep the dialog open only when the account is still in use; that error is actionable.
      if (!String(errorText(error)).includes("当前正在使用")) setDeletingAccount(null);
      showError(`未能删除 ${deletingAccount.label}`, error);
    } finally {
      inFlight.current = false;
      setBusy(null);
    }
  };

  const useOfficial = async (account?: OfficialAccountSummary, adding = false) => {
    if (!beginAction()) return;
    setAddMenuOpen(false);
    officialCancelled.current = false;
    setBusy("official");
    setProgress({
      operation: "official",
      title: adding ? account ? `重新登录 ${account.label}` : "添加官方账号" : `切换到 ${account?.label ?? "官方登录"}`,
      stage: adding ? "准备登录" : "准备切换",
      detail: adding
        ? account ? "请在浏览器登录这个账号；相同账号会原位更新，当前线路保持不变。" : "请在浏览器登录要添加的账号，当前线路保持不变。"
        : "正在检查选中的官方账号。",
      current: 0,
      total: 7,
      done: false,
    });
    try {
      const report = adding ? await cswitchApi.addOfficialAccount()
        : account ? await cswitchApi.activateOfficialAccount(account.id)
        : await cswitchApi.startOfficialLogin();
      setUsageEpoch((value) => value + 1);
      const title = officialCancelled.current ? "取消请求到达时，操作已完成"
        : adding ? account ? "账号登录已更新" : "账号已保存，点击卡片即可切换"
        : `已切换到 ${account?.label ?? "官方登录"}`;
      await finish(title, report);
    } catch (error) {
      const message = errorText(error);
      if (message !== "官方登录已取消") showError(adding ? "官方登录未完成" : "官方账号切换未完成", message);
    } finally {
      officialCancelled.current = false;
      inFlight.current = false;
      setProgress(null);
      setBusy(null);
    }
  };

  const toggleKeepOfficialAuth = async () => {
    if (!beginAction()) return;
    const enabled = !state.keepOfficialAuth;
    setBusy("keep-auth");
    try {
      const next = await cswitchApi.setKeepOfficialAuth(enabled);
      setState(next);
      setNotice(completed(enabled ? "路由模式已开启" : "路由模式已关闭，请重新打开 Codex 使用原请求地址", next.warnings));
    } catch (error) {
      showError(enabled ? "无法开启路由模式" : "无法关闭路由模式", error);
    } finally {
      inFlight.current = false;
      setProgress(null);
      setBusy(null);
    }
  };

  const cancelOfficial = async () => {
    officialCancelled.current = true;
    setProgress(null);
    setBusy("official-cancelling");
    try {
      await cswitchApi.cancelOfficialLogin();
      if (officialCancelled.current) setNotice(completed("已请求取消，正在结束登录"));
    } catch (error) {
      showError("无法取消官方登录", error);
    }
  };

  useEffect(() => {
    if (!addMenuOpen) return;
    const outside = (event: PointerEvent) => {
      if (!addMenuRef.current?.contains(event.target as Node)) setAddMenuOpen(false);
    };
    const escape = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        setAddMenuOpen(false);
        addMenuRef.current?.querySelector<HTMLButtonElement>(".add-button")?.focus();
      }
    };
    document.addEventListener("pointerdown", outside);
    document.addEventListener("keydown", escape);
    return () => {
      document.removeEventListener("pointerdown", outside);
      document.removeEventListener("keydown", escape);
    };
  }, [addMenuOpen]);

  useEffect(() => {
    if (isLoading || hasDialog || initialWindowFitted.current) return;
    // Fit once after the initial queries settle; subsequent refreshes never resize.
    if (state.officialAccounts.some(({ id }) => !officialUsage[id] || officialUsage[id].checking)
      || state.providers.some(({ id, hasApiKey }) => hasApiKey && (!providerUsage[id] || providerUsage[id].checking))) return;
    const frame = window.requestAnimationFrame(() => {
      const shell = shellRef.current;
      if (!shell) return;
      const header = shell.querySelector<HTMLElement>(".topbar");
      const main = shell.querySelector<HTMLElement>("main");
      const height = Math.ceil((header?.offsetHeight ?? 0) + (main?.offsetHeight ?? 0));
      initialWindowFitted.current = true;
      void cswitchApi.fitInitialWindow(height).catch((error) => {
        setNotice((current) => current ?? completed("窗口大小未能自动调整", [errorText(error)]));
      });
    });
    return () => window.cancelAnimationFrame(frame);
  }, [isLoading, state.providers, state.officialAccounts, officialUsage, providerUsage, hasDialog]);

  const percent = progress && progress.total > 0
    ? Math.min(100, Math.round((progress.current / progress.total) * 100))
    : 0;

  return (
    <div ref={shellRef} className={`app-shell${state.keepOfficialAuth ? " routing-active" : ""}`}>
      {notice && !progress && (
        <OperationNotice key={notice.title + notice.detail} notice={notice} onClose={() => setNotice(null)} />
      )}

      <header className="topbar">
        <h1 className="sr-only">CSwitch</h1>
        <div className="route-control">
          <button
            id="resident-route"
            className={`switch${state.keepOfficialAuth ? " on" : ""}`}
            type="button"
            role="switch"
            aria-checked={state.keepOfficialAuth}
            aria-labelledby="resident-route-label"
            aria-busy={busy === "keep-auth"}
            disabled={locked}
            onClick={() => void toggleKeepOfficialAuth()}
          >
            <span />
          </button>
          <label id="resident-route-label" htmlFor="resident-route">
            <Route size={18} strokeWidth={1.8} aria-hidden="true" />路由模式
          </label>
        </div>
        <div ref={addMenuRef} className="add-menu" onBlur={(event) => {
          if (!event.currentTarget.contains(event.relatedTarget)) setAddMenuOpen(false);
        }}>
          <button className="add-button" type="button" aria-label="添加账号或供应商" title="添加"
            aria-expanded={addMenuOpen} aria-controls="add-options" disabled={locked}
            onClick={() => setAddMenuOpen((open) => !open)}>
            <ListPlus size={21} strokeWidth={1.85} aria-hidden="true" />
          </button>
          {addMenuOpen && (
            <div id="add-options" className="add-menu-options" role="group" aria-label="添加类型">
              <button type="button" onClick={openAdd}><KeyRound size={17} />添加 API 供应商</button>
              <button type="button" onClick={() => void useOfficial(undefined, true)}><CircleUserRound size={17} />添加官方账号</button>
            </div>
          )}
        </div>
      </header>

      <main>
        <section className="provider-list" aria-label="官方账号列表">
          {state.officialAccounts.map((account) => {
            const usage = officialUsage[account.id];
            const reauthRequired = usage?.data?.health === "reauth_required";
            const subscription = usage?.data?.health === "valid"
              ? (usage.data.plan ? <PlanBadge plan={usage.data.plan} /> : "订阅信息未返回")
              : usage?.checking
                ? "正在查询订阅"
                : reauthRequired
                  ? "登录已失效"
                  : "订阅信息暂不可用";
            return (
              <article key={account.id} className={`provider-card official-card${account.active ? " active" : ""}`}>
                <button className="provider-select official-account-select" type="button" disabled={locked}
                  onClick={() => void useOfficial(account, reauthRequired)}
                  aria-label={reauthRequired
                    ? `重新登录官方账号 ${account.label}`
                    : `切换到官方账号 ${account.label}`}>
                  <span className="provider-icon official-icon" aria-hidden="true"><CircleUserRound size={20} /></span>
                  <span className="provider-copy">
                    <span className="provider-title-row"><strong title={account.label}>{account.label}</strong>
                      {account.active && <span className="active-badge"><Check size={12} />当前</span>}
                    </span>
                    <span className="provider-meta">{subscription}</span>
                  </span>
                </button>
                <div className="provider-actions">
                  <button className="icon-button delete-button" type="button"
                    aria-label={`删除官方账号 ${account.label}`}
                    title={account.active ? "当前账号不能删除，请先切换到其他线路" : "删除"}
                    disabled={locked || account.active}
                    onClick={() => setDeletingAccount(account)}>
                    <Trash2 size={16} />
                  </button>
                  <button className="icon-button" type="button" disabled={locked}
                    onClick={() => void useOfficial(account, reauthRequired)}
                    aria-label={reauthRequired
                      ? `重新登录官方账号 ${account.label}`
                      : `切换到官方账号 ${account.label}`}
                    title={reauthRequired ? "重新登录" : "登录"}>
                    {busy === "official" ? <LoaderCircle className="spinner" size={18} /> : <LogIn size={18} />}
                  </button>
                </div>
                <OfficialUsagePanel
                  account={account}
                  usage={usage}
                  disabled={locked}
                  onRefresh={() => refreshAccountUsage(account.id)}
                  onReauth={() => void useOfficial(account, true)}
                />
              </article>
            );
          })}
          {state.officialAccounts.length === 0 && <article className={`provider-card official-card${state.officialActive ? " active" : ""}`}>
            <button className="provider-select" type="button" disabled={locked} onClick={() => void useOfficial()}>
              <span className="provider-icon official-icon" aria-hidden="true">
                <CircleUserRound size={20} />
              </span>
              <span className="provider-copy">
                <span className="provider-title-row">
                  <strong>官方登录</strong>
                  {state.officialActive && (
                    <span className="active-badge"><Check size={12} /> 当前</span>
                  )}
                </span>
                <span className="provider-meta"><span>尚未登录</span></span>
              </span>
              {busy === "official" ? <LoaderCircle className="spinner" size={18} /> : <LogIn size={18} />}
            </button>
            {busy === "official" && (
              <div className="provider-actions">
                <button className="cancel-login-button" type="button" onClick={cancelOfficial}>取消</button>
              </div>
            )}
          </article>}
        </section>

        <section className="provider-list" aria-label="API 供应商列表" aria-busy={isLoading}>
          <h2 className="sr-only">API 供应商</h2>
          {isLoading && <div className="loading-row"><LoaderCircle className="spinner" size={22} /></div>}
          {!isLoading && state.providers.length === 0 && (
            <div className="empty-state">
              <Plus size={21} />
              <button type="button" onClick={openAdd}>添加第一个供应商</button>
            </div>
          )}
          {state.providers.map((provider) => (
            <ProviderCard
              key={provider.id}
              provider={provider}
              usage={providerUsage[provider.id]}
              disabled={locked}
              activating={busy === provider.id}
              onActivate={() => void activate(provider)}
              onEdit={() => openEdit(provider)}
              onRefreshModels={() => void refreshModels(provider)}
              onRefreshUsage={() => refreshProviderUsage(provider.id)}
              onDelete={() => setDeletingProvider(provider)}
              onEnableRouting={() => setRoutingProvider(provider)}
            />
          ))}
        </section>
      </main>

      {providerDialogOpen && (
        <ProviderDialog
          provider={editingProvider}
          busy={busy === "save"}
          onCancel={() => {
            if (busy !== "save") setProviderDialogOpen(false);
          }}
          onSubmit={(draft) => void save(draft)}
        />
      )}

      {routingProvider && (
        <ConfirmDialog
          title="启用本地路由"
          message={`${routingProvider.name} 使用 ${routingProvider.protocol === "openai_chat" ? "Chat Completions" : "Anthropic Messages"}，需要转换为 Responses 协议。`}
          confirmLabel="启用并切换"
          busy={busy === "route"}
          onCancel={() => {
            if (busy !== "route") setRoutingProvider(null);
          }}
          onConfirm={() => void enableRouting()}
        />
      )}

      {progress && (
        <div className="progress-overlay" role="dialog" aria-modal="true" aria-labelledby="progress-title">
          <div className="progress-card">
            <h2 id="progress-title">{progress.title}</h2>
            <p className="progress-stage">{progress.stage}</p>
            {progress.detail && <p className="progress-detail">{progress.detail}</p>}
            <div className="progress-track" aria-hidden="true">
              <span style={{ width: `${percent}%` }} />
            </div>
            <div className="progress-meta">
              <span aria-live="polite">{progress.current}/{progress.total}</span>
              <span>{percent}%</span>
            </div>
            {progress.operation === "official" && (
              <button className="cancel-login-button" type="button" onClick={cancelOfficial}>
                取消官方登录
              </button>
            )}
          </div>
        </div>
      )}

      {deletingProvider && (
        <ConfirmDialog
          title="删除供应商"
          message={`确定删除 ${deletingProvider.name} 吗？保存的 API Key 和模型目录会一并删除。`}
          confirmLabel="删除"
          destructive
          busy={busy === "delete"}
          onCancel={() => {
            if (busy !== "delete") setDeletingProvider(null);
          }}
          onConfirm={() => void removeProvider()}
        />
      )}

      {deletingAccount && (
        <ConfirmDialog
          title="删除官方账号"
          message={`确定删除 ${deletingAccount.label} 吗？保存的登录凭据会一并删除，之后需要重新登录才能使用这个账号。`}
          confirmLabel="删除"
          destructive
          busy={busy === "delete-official"}
          onCancel={() => {
            if (busy !== "delete-official") setDeletingAccount(null);
          }}
          onConfirm={() => void removeAccount()}
        />
      )}
    </div>
  );
}

export default App;
