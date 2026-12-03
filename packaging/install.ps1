# Instala o pacote esparso já pronto (ArcDockWin.msix + arcdockwin.cer, da release do fork),
# sem precisar do Windows SDK. Deixe os três arquivos na pasta do arcdockwin.exe e rode:
#
#   powershell -ExecutionPolicy Bypass -File instalar-notificacoes.ps1
#
# Pede o UAC uma vez para confiar no certificado do ArcDockWin neste PC.
param(
    [string] $ExeDir
)
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
if (-not $ExeDir) { $ExeDir = $here }
$ExeDir = (Resolve-Path $ExeDir).Path
if (-not (Test-Path (Join-Path $ExeDir 'arcdockwin.exe'))) { throw "arcdockwin.exe não está em $ExeDir" }
$msix = Join-Path $here 'ArcDockWin.msix'
$cer = Join-Path $here 'arcdockwin.cer'

$thumb = (New-Object System.Security.Cryptography.X509Certificates.X509Certificate2 $cer).Thumbprint
if (-not (Get-ChildItem Cert:\LocalMachine\TrustedPeople | Where-Object { $_.Thumbprint -eq $thumb })) {
    Write-Host 'Confirme o UAC para confiar no certificado do ArcDockWin neste PC...'
    $p = Start-Process certutil.exe -ArgumentList '-addstore', 'TrustedPeople', "`"$cer`"" -Verb RunAs -Wait -PassThru
    if ($p.ExitCode -ne 0) { throw "certutil falhou ($($p.ExitCode))" }
}

Get-AppxPackage -Name 'ArcDockWin.Local' | Remove-AppxPackage -ErrorAction SilentlyContinue
Add-AppxPackage -Path $msix -ExternalLocation $ExeDir
Get-AppxPackage -Name 'ArcDockWin.Local' | Select-Object Name, Version, Status
Write-Host 'Pronto. Reinicie o ArcDockWin e ligue o "Não perturbe" do Windows.'
