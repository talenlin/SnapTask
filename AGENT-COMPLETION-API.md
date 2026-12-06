# Agent 完成纪要接口

Codex、DSH 等工具完成一项工作后，可以把标题和完成纪要提交给 SnapTask。请求先在本机事务中保存；工作台如已为当前飞书连接开启后台上传，之后由原有队列处理。接口本身不直接请求飞书。

## 开启

在工作台“设置 → 本机 API · 输入法与 Agent”点击“开启接口”，保存仅显示一次的连接令牌。旧令牌丢失时可在这里重新生成。监听地址仅为 `127.0.0.1`，关闭接口即停止监听。不要把令牌放在仓库、任务纪要或聊天记录里。

把令牌放入运行 harness 的用户环境变量 `SNAPTASK_API_TOKEN`。本机脚本从 SnapTask 的地址发现文件读取动态端口；应用必须处于运行状态。

## 提交

`POST /v1/agent-completions`，带请求头 `Authorization: Bearer <token>`、`Idempotency-Key: <16–128 位字母数字或 -_>`、`Content-Type: application/json`。

请求体最多 4096 字节；标题最多 200 字、纪要最多 3000 字。超过字节上限时可在 harness 中压缩纪要后再提交。

```json
{
  "source": "codex",
  "title": "整理发布说明",
  "summary": "完成：更新使用说明。验证：本地构建通过。遗留：等待新设备验收。",
  "externalTaskId": "run-20261206-001"
}
```

`source` 可写 `codex`、`dsh` 等标识。`externalTaskId` 是可选的 harness 任务编号。`taskId` 可选，填写现有 SnapTask 任务 ID 时，接口要求 `title` 与现有任务名称一致；随后把纪要追加到任务详情并将进度设为 100%。不填 `taskId` 时，新建一条已完成任务，纪要作为详情。两种情况都能撤销任务内容修改。同一 `Idempotency-Key` 与相同请求重复提交返回原结果；同键不同内容返回 HTTP 409。

成功响应包含 `operationId`、本地 `task.id`、`action` (`created` 或 `updated`)。可用 `GET /v1/operations/{operationId}` 核对提交结果。响应中的 `cloudSync: handledByExistingSettings` 只表示沿用现有同步设置，不代表云端已写入。飞书状态请在工作台查看。

## PowerShell 调用示例

`scripts/post-agent-completion.ps1` 根据 `source + externalTaskId` 生成固定请求编号。重试同一完成事件时，务必沿用相同标题和纪要。

```powershell
$env:SNAPTASK_API_TOKEN = '<从 SnapTask 设置中取得的令牌>'
./scripts/post-agent-completion.ps1 -Source codex -ExternalTaskId 'run-20261206-001' `
  -Title '整理发布说明' -Summary '完成使用说明；本地构建通过。'
```

也可提供 `-SummaryFile <UTF-8 文本路径>`，适合较长的纪要；更新已有任务时再加 `-TaskId <SnapTask 任务 ID>`。脚本不会读取飞书凭据，也不会直接写飞书。

将上述调用配置在 harness 的“任务成功结束”动作中，并传入每次任务的稳定编号、标题和完成摘要。接口不会自行感知 Codex 或 DSH 的运行结束；没有配置结束动作时，不会自动生成纪要。只有真正完成的任务才应调用，失败或中止的任务不要以完成状态提交。
