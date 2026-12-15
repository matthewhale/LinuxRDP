# Copy LinuxRDP to a remote Ubuntu machine over SSH and install it.
# Set LINUXRDP_SSH=user@host before running.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
Set-Location $root

if (-not $env:LINUXRDP_SSH) {
    throw "Set LINUXRDP_SSH=user@host before running install-laptop.ps1"
}
$target = $env:LINUXRDP_SSH
$remote = 'LinuxRDP'

Write-Output "Checking SSH to $target"
ssh -o BatchMode=yes -o ConnectTimeout=8 -o StrictHostKeyChecking=accept-new $target "echo connected"

$files = New-Object System.Collections.Generic.List[string]
foreach ($rel in @('.gitignore', 'Cargo.toml', 'install.sh', 'README.md')) {
    if (Test-Path (Join-Path $root $rel)) {
        $files.Add("LinuxRDP/$($rel -replace '\\','/')")
    }
}
Get-ChildItem (Join-Path $root 'src') -Recurse -File | ForEach-Object {
    $files.Add('LinuxRDP/' + ($_.FullName.Substring($root.Length + 1) -replace '\\', '/'))
}
Get-ChildItem (Join-Path $root 'scripts') -Recurse -File -ErrorAction SilentlyContinue | ForEach-Object {
    $files.Add('LinuxRDP/' + ($_.FullName.Substring($root.Length + 1) -replace '\\', '/'))
}

$list = Join-Path $env:TEMP 'linuxrdp-filelist.txt'
$archive = Join-Path $env:TEMP 'linuxrdp-src.tar.gz'
$files | Set-Content -Path $list -Encoding ascii
if (Test-Path $archive) { Remove-Item $archive -Force }
& tar -czf $archive -C (Split-Path $root -Parent) -T $list
if ($LASTEXITCODE -ne 0) { throw "tar failed: $LASTEXITCODE" }

Write-Output "Uploading source"
scp -o BatchMode=yes -o ConnectTimeout=20 $archive "${target}:/tmp/linuxrdp-src.tar.gz"
# Remote steps are bash only (run on the laptop), never PowerShell.
$remoteCmd = @(
    'set -euo pipefail'
    "rm -rf ~/$remote && mkdir -p ~/$remote"
    'tar -xzf /tmp/linuxrdp-src.tar.gz -C ~'
    "chmod +x ~/$remote/install.sh ~/$remote/scripts/*.sh"
    "bash ~/$remote/install.sh"
) -join '; '
ssh -o BatchMode=yes $target $remoteCmd
if ($LASTEXITCODE -ne 0) {
    throw @"
Remote install failed (exit $LASTEXITCODE). On the laptop in bash run:
  cd ~/$remote && ./install.sh
Quick rebuild without sudo:
  cd ~/$remote && ./scripts/remote-build.sh
From WSL/Git Bash on a dev machine:
  ./scripts/push-laptop.sh
"@
}
Write-Output "LinuxRDP install finished on $target"
