#Requires -Version 5.1
<#
.SYNOPSIS
    可选的 signtool / 代码签名钩子（默认关闭）。

.DESCRIPTION
    Blushift 当前发布策略：**未签名构建**。
    本脚本是占位钩子：默认什么都不做（exit 0），仅打印未签名说明；
    当显式提供证书指纹（或设置环境变量 BLUSHIFT_SIGN_CERT_THUMBPRINT）时，
    生成一个 Tauri `--config` 覆盖 JSON，交给 package-thin.ps1 -ConfigPath 使用。

    为什么默认不做任何事：
      - 证书指纹/时间戳 URL 与构建环境绑定，不能硬编码进仓库；
      - 没有证书时若配置了签名，tauri build 会在打包阶段直接失败。

    启用方式（示例）：
      $env:BLUSHIFT_SIGN_CERT_THUMBPRINT = 'ABCDEF...'          # 证书指纹（cert store）
      $env:BLUSHIFT_SIGN_TIMESTAMP_URL   = 'http://timestamp.digicert.com'
      powershell -File tools/packaging/sign-tool-hook.ps1 -OutConfig target/packaging/tauri.sign.conf.json
      powershell -File tools/packaging/package-thin.ps1    -ConfigPath <上面生成的 json>
      powershell -File tools/packaging/package-offline.ps1 -ConfigPath <上面生成的 json>

    thin 与 offline 都支持 -ConfigPath（offline 会把它叠加在资源映射配置之后，可多次 --config）。
    打包脚本用 Get-AuthenticodeSignature 实测产物签名状态写入 manifest（signed 字段），
    不依赖本脚本的假设。

    自定义签名命令（Azure Artifact Signing / SignPath 等，经 %1 传入待签文件）：
      powershell -File tools/packaging/sign-tool-hook.ps1 `
          -OutConfig target/packaging/tauri.sign.conf.json `
          -SignCommand 'C:\tools\signtool.exe sign /fd sha256 /tr http://timestamp.digicert.com /td sha256 /a %1'

.EXAMPLE
    # 默认：打印“未签名”说明，不写任何配置
    powershell -File tools/packaging/sign-tool-hook.ps1
#>
[CmdletBinding()]
param(
    [string]$OutConfig,
    [string]$Thumbprint,
    [string]$TimestampUrl = 'http://timestamp.digicert.com',
    [ValidateSet('sha256', 'sha384', 'sha512')]
    [string]$DigestAlgorithm = 'sha256',
    [switch]$Tsp,
    # 自定义签名命令模板（含 %1 占位符）；设置后优先级高于证书指纹。
    [string]$SignCommand
)

. "$PSScriptRoot\common.ps1"

if (-not $Thumbprint) { $Thumbprint = [string]$env:BLUSHIFT_SIGN_CERT_THUMBPRINT }
if ([string]::IsNullOrWhiteSpace($Thumbprint)) { $Thumbprint = $null }

Write-Section 'Blushift 代码签名钩子（占位，默认关闭）'

if (-not $Thumbprint -and -not $SignCommand) {
    Write-Host @'
当前为「未签名构建」策略。
  - 发布产物没有 Authenticode 签名，用户首次运行会看到 SmartScreen
    “Windows 已保护你的电脑”提示（需点「更多信息 → 仍要运行」）；
  - 发布页面应同时公布安装包 SHA256（见 dist-packages\*.manifest.json）；
  - 未来如需签名，设置证书指纹后重新运行本脚本生成 --config，再 package:thin。

未提供证书/签名命令，未生成任何配置（exit 0）。
'@
    exit 0
}

if (-not $OutConfig) {
    $OutConfig = Join-Path $script:TauriDir 'target\packaging\tauri.sign.conf.json'
}

$windows = [ordered]@{
    digestAlgorithm = $DigestAlgorithm
    tsp             = [bool]$Tsp
}

if ($SignCommand) {
    $parts = $SignCommand.Trim() -split '\s+', 2
    $customArgs = @('%1')
    if ($parts.Count -gt 1) {
        $customArgs = @($parts[1] -split '\s+')
    }
    # 自定义命令模式下 tauri 要求 args 内含 %1 占位符
    if (-not (($customArgs -join ' ').Contains('%1'))) {
        $customArgs = @($customArgs) + '%1'
    }
    $windows['signCommand'] = [ordered]@{
        cmd  = $parts[0]
        args = $customArgs
    }
}
else {
    $windows['certificateThumbprint'] = $Thumbprint
    $windows['timestampUrl'] = $TimestampUrl
}

$overlay = [ordered]@{ bundle = [ordered]@{ windows = $windows } }
Write-JsonFile -Object $overlay -Path $OutConfig

Write-Host "已生成签名配置：$OutConfig"
Write-Host '用法：'
Write-Host "    powershell -File tools/packaging/package-thin.ps1 -ConfigPath `"$OutConfig`""
Write-Host ''
Write-Host '注意：签名失败时 tauri build 会中止；证书需在「当前用户/本机证书存储」且私钥可访问。' -ForegroundColor Yellow
Write-Host "输出（供文档记录）：$OutConfig" -ForegroundColor Green
exit 0
