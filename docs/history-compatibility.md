# 历史消息兼容调查

2026-12-08 核对了两个项目的实际实现，再按 CSwitch 的事务和路由结构实现适配。

| 项目 | 对应修复 | CSwitch 的处理 |
| --- | --- | --- |
| CC Switch | [PR #9756](https://github.com/farion1231/cc-switch/pull/9756) 将 Chat 和 Anthropic 转换生成的消息编号统一为 `msg_`，覆盖流式和非流式。该修复没有改写已保存的历史。 | 现有转换器已生成 `msg_` 编号；新增普通切换时的历史修复，覆盖第三方原生 Responses 已返回的异常编号。 |
| Magpie | [Issue #4525](https://github.com/yetone/magpie/issues/4525) 及 `internal/gateway/codex_backend.go` 的 `plainItemIDs` 检查字符和 64 字符长度，区分条目 `id` 与工具配对 `call_id`。 | 官方 HTTP 和旧 WebSocket 入口移除不合规消息的可选 `id`。历史文件中的异常消息编号稳定映射为 `msg_` 后跟 128 位摘要。原编号达到 36 字节时沿用十六进制编码，较短时用无填充 Base64url 将新编号缩至 26 字节。修复时同步消息引用，工具配对编号保持原值。 |
| Magpie | `internal/sessions/codex_portable.go` 的 `fitLine` 保持修改行的字节长度，避免分页和分支历史中的偏移失效。 | 修改行及分页首行保持原字节数；无法容纳目标 JSON 时停止操作，原文件保留。变化行纳入 CSwitch 已有备份与恢复事务。 |

核对的源码版本：Magpie `003ea565e1e3097cc60c3c581a3c295c1b640778`；CC Switch 消息编号修复提交 `a2de62b`。这里借鉴边界处理并用 Rust 实现，没有把其他项目的网关、重试或账号架构整体引入。

本次覆盖消息编号前缀错误、非法字符和超长消息编号。加密思考不能解密、服务端响应引用过期、工具调用缺少结果属于不同问题；本次不删除这些内容，也不自动重发推理请求。

普通模式升级后重新应用当前供应商即可触发历史检查。官方路由模式在新请求发出前处理，现有 WebSocket 客户端同样覆盖。已运行的旧版本需要重新打开新版程序后才会生效。
