import { AlertCircle, Check, Copy, TriangleAlert } from "lucide-react";
import { useState } from "react";
import type { Notice } from "../lib/notices";

export function OperationNotice({ notice, onClose }: { notice: Notice; onClose: () => void }) {
  const [copyLabel, setCopyLabel] = useState("复制详情");
  const { kind, title, detail } = notice;
  const Icon = kind === "success" ? Check : kind === "warning" ? TriangleAlert : AlertCircle;
  const copy = async () => {
    try {
      await navigator.clipboard.writeText([title, detail].filter(Boolean).join("\n"));
      setCopyLabel("已复制");
    } catch {
      setCopyLabel("复制失败，请选中文字复制");
    }
  };
  return (
    <section className={`notice ${kind}`} aria-label="操作结果">
      <div className="notice-body" role={kind === "error" ? "alert" : "status"} tabIndex={detail ? 0 : undefined}>
        <div className="notice-heading"><Icon size={17} aria-hidden="true" /><strong>{title}</strong></div>
        {detail && <div className="notice-detail">{detail}</div>}
      </div>
      {kind !== "success" && (
        <div className="notice-actions">
          <button type="button" onClick={() => void copy()}><Copy size={13} aria-hidden="true" />{copyLabel}</button>
          <button type="button" onClick={onClose} aria-label="关闭提示">知道了</button>
        </div>
      )}
    </section>
  );
}
