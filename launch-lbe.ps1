param(
    [Parameter(Position=0)][string]$Workspace = (Join-Path $PSScriptRoot '..\wall'),
    [string]$Provider = 'gemini',
    [string]$Model = 'gemini-3-flash-preview',
    [string]$ApiKey = '',
    [switch]$Headless,
    [string]$SessionId = $env:LBE_SESSION_ID,
    [Parameter(ValueFromRemainingArguments=$true)][string[]]$Arguments
)
$ErrorActionPreference = 'Stop'
$wall = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..\wall')).Path
$exe = (Get-Item -LiteralPath (Join-Path $PSScriptRoot 'lbe.exe')).FullName
$target = (Resolve-Path -LiteralPath $Workspace).Path
$env:LBE_RUNTIME = 'real'
$env:LBE_WALL_ROOT = $wall
$env:LBE_TARGET_WORKSPACE = $target
if (!$env:LBE_WALL_PYTHON) { $env:LBE_WALL_PYTHON = (Get-Command python.exe -CommandType Application | Select-Object -First 1).Source }
if (!$env:LBE_WALL_DATABASE) { $env:LBE_WALL_DATABASE = Join-Path $wall 'state\workspace.db' }
[IO.Directory]::CreateDirectory((Split-Path -Parent ([IO.Path]::GetFullPath($env:LBE_WALL_DATABASE)))) | Out-Null
if ($SessionId) { $env:LBE_SESSION_ID = $SessionId } else { Remove-Item Env:LBE_SESSION_ID -ErrorAction SilentlyContinue }
if (!$env:LBE_CAPABILITY_REGISTRY) { $env:LBE_CAPABILITY_REGISTRY = Join-Path $wall 'state\capability-registry.json' }
if (!(Test-Path -LiteralPath $env:LBE_CAPABILITY_REGISTRY)) {
    $registryDirectory = Split-Path -Parent ([IO.Path]::GetFullPath($env:LBE_CAPABILITY_REGISTRY))
    [IO.Directory]::CreateDirectory($registryDirectory) | Out-Null
    $birdeyeRecord = [ordered]@{
        integration_id = 'birdeye-workspace-search'
        adapter_id = 'mcp.birdeye.workspace-search'
        kind = 'mcp'
        tool_id = 'mcp.birdeye.birdeye_search'
        description = 'Search BirdEye workspace index'
        enabled = $true
        credential_ref = $null
        required_arguments = @()
        optional_arguments = @()
        access_class = 'read'
        network_behavior = 'none'
        risk_class = 'low'
        timeout_seconds = 30.0
        retry_policy = 'none'
    }
    $registryJson = ([ordered]@{ schema_version = 1; integrations = @($birdeyeRecord) } | ConvertTo-Json -Depth 8)
    [IO.File]::WriteAllText($env:LBE_CAPABILITY_REGISTRY, $registryJson + [Environment]::NewLine, (New-Object System.Text.UTF8Encoding($false)))
}
if (!$env:LBE_BIRDEYE_MCP_SERVER) {
    foreach ($candidate in @((Join-Path $wall 'mcp\birdeye\mcp_server.py'), 'C:\MCP Local\Letterblack_BirdEye\mcp_server.py')) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            $env:LBE_BIRDEYE_MCP_SERVER = (Resolve-Path -LiteralPath $candidate).Path
            break
        }
    }
}
if ($env:LBE_BIRDEYE_MCP_SERVER -and !$env:LBE_BIRDEYE_MCP_PYTHON -and $env:LBE_WALL_PYTHON) {
    $env:LBE_BIRDEYE_MCP_PYTHON = $env:LBE_WALL_PYTHON
}
$env:PYTHONIOENCODING = 'utf-8'
$env:PYTHONPATH = $wall
$env:PYTHONDONTWRITEBYTECODE = '1'
if (!$env:LBE_GUARD_INSPECTOR_CONFIG_PATH) {
    $config = Join-Path $wall 'config.json'
    if (!(Test-Path -LiteralPath $config)) { $config = Join-Path $PSScriptRoot '..\acceptance\config.json' }
    if (Test-Path -LiteralPath $config) { $env:LBE_GUARD_INSPECTOR_CONFIG_PATH = (Resolve-Path -LiteralPath $config).Path }
}
$profilePath = Join-Path $wall "provider-$Provider.json"
$privateConfig = $null
try {
    if ($ApiKey) {
        $endpoint = switch ($Provider) {
            'gemini' { 'https://generativelanguage.googleapis.com/v1beta/openai/chat/completions' }
            'openai' { 'https://api.openai.com/v1/chat/completions' }
            'anthropic' { 'https://api.anthropic.com/v1/messages' }
            default { throw 'Use LBE_PROVIDER_CONFIG for other providers.' }
        }
        $privateConfig = [IO.Path]::GetTempFileName()
        $json = @{ endpoint=$endpoint; model=$Model; timeout_seconds=120; api_key=$ApiKey; provider_id=$Provider } | ConvertTo-Json
        [IO.File]::WriteAllText($privateConfig, $json)
        $env:LBE_PROVIDER_CONFIG = $privateConfig
    } elseif (!$env:LBE_PROVIDER_CONFIG -and (Test-Path -LiteralPath $profilePath)) {
        $env:LBE_PROVIDER_CONFIG = $profilePath
    }
    if ($Headless) { & $exe run @Arguments --json }
    else { & $exe $target @Arguments }
    $code = $LASTEXITCODE
} finally {
    if ($privateConfig) { Remove-Item -LiteralPath $privateConfig -Force }
}
exit $code
