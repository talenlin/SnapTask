param(
    [Parameter(Mandatory=$true)][string]$Title,
    [Parameter(Mandatory=$true)][string]$ExternalTaskId,
    [string]$Source = 'codex',
    [string]$Summary,
    [string]$SummaryFile,
    [string]$TaskId,
    [string]$DiscoveryPath = (Join-Path $env:APPDATA 'app.snaptask.desktop\ime-api.json')
)

$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($env:SNAPTASK_API_TOKEN)) {
    throw '请先在当前用户环境中设置 SNAPTASK_API_TOKEN；不要将令牌写入脚本或仓库。'
}
if ($SummaryFile) {
    if ($Summary) { throw 'Summary 和 SummaryFile 只能提供一个。' }
    $Summary = Get-Content -LiteralPath $SummaryFile -Raw -Encoding utf8
}
if ([string]::IsNullOrWhiteSpace($Summary)) { throw '请提供 Summary 或 SummaryFile。' }
if (-not (Test-Path -LiteralPath $DiscoveryPath -PathType Leaf)) {
    throw '未找到 SnapTask 本机 API 地址。请在工作台设置中开启本机 API。'
}
$discovery = Get-Content -LiteralPath $DiscoveryPath -Raw -Encoding utf8 | ConvertFrom-Json
if ($discovery.apiVersion -ne 1 -or $discovery.port -lt 1 -or $discovery.port -gt 65535) {
    throw 'SnapTask 本机 API 地址文件无效。'
}
$sha = [System.Security.Cryptography.SHA256]::Create()
try { $hash = $sha.ComputeHash([System.Text.Encoding]::UTF8.GetBytes("$Source`n$ExternalTaskId")) }
finally { $sha.Dispose() }
$idempotencyKey = 'agt_' + ([System.BitConverter]::ToString($hash) -replace '-', '').ToLowerInvariant()
$payload = @{ source=$Source; title=$Title; summary=$Summary; externalTaskId=$ExternalTaskId }
if ($TaskId) { $payload.taskId=$TaskId }
$json = $payload | ConvertTo-Json -Compress -Depth 4
$headers = @{ Authorization="Bearer $env:SNAPTASK_API_TOKEN"; 'Idempotency-Key'=$idempotencyKey }
Invoke-RestMethod -Uri "http://127.0.0.1:$($discovery.port)/v1/agent-completions" -Method Post -Headers $headers -ContentType 'application/json; charset=utf-8' -Body ([System.Text.Encoding]::UTF8.GetBytes($json))
