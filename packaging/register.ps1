# Registra o pacote esparso do ArcDockWin, que dá ao arcdockwin.exe a identidade que o Windows
# exige para liberar as notificações à Dynamic Island.
#
#   powershell -ExecutionPolicy Bypass -File packaging\register.ps1 -ExeDir "C:\pasta\do\arcdockwin"
#
# Cria (uma vez) um certificado próprio "CN=ArcDockWin Local", pede o UAC para marcá-lo como
# confiável neste PC (Pessoas Confiáveis da máquina), monta e assina o .msix e registra com a
# pasta do exe como local externo. Rodar de novo atualiza o registro.
param(
    [Parameter(Mandatory)] [string] $ExeDir
)
$ErrorActionPreference = 'Stop'
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$subject = 'CN=ArcDockWin Local'
$ExeDir = (Resolve-Path $ExeDir).Path
if (-not (Test-Path (Join-Path $ExeDir 'arcdockwin.exe'))) { throw "arcdockwin.exe não está em $ExeDir" }

$sdk = Get-ChildItem 'C:\Program Files (x86)\Windows Kits\10\bin' -Directory |
    Where-Object { Test-Path (Join-Path $_.FullName 'x64\makeappx.exe') } |
    Sort-Object Name -Descending | Select-Object -First 1
if (-not $sdk) { throw 'Windows SDK (makeappx/signtool) não encontrado' }
$makeappx = Join-Path $sdk.FullName 'x64\makeappx.exe'
$signtool = Join-Path $sdk.FullName 'x64\signtool.exe'

$work = Join-Path $env:TEMP 'arcdockwin-pkg'
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force (Join-Path $work 'layout\Assets') | Out-Null
Copy-Item (Join-Path $here 'AppxManifest.xml') (Join-Path $work 'layout')
Copy-Item (Join-Path $here '..\assets\icon-256.png') (Join-Path $work 'layout\Assets\logo.png')

# Certificado: reaproveita o que já existe no usuário.
$cert = Get-ChildItem Cert:\CurrentUser\My | Where-Object { $_.Subject -eq $subject -and $_.NotAfter -gt (Get-Date) } |
    Select-Object -First 1
if (-not $cert) {
    $cert = New-SelfSignedCertificate -Type Custom -Subject $subject -KeyUsage DigitalSignature `
        -FriendlyName 'ArcDockWin (pacote local)' -CertStoreLocation Cert:\CurrentUser\My `
        -TextExtension @('2.5.29.37={text}1.3.6.1.5.5.7.3.3', '2.5.29.19={text}') -NotAfter (Get-Date).AddYears(10)
}
$trusted = Get-ChildItem Cert:\LocalMachine\TrustedPeople | Where-Object { $_.Thumbprint -eq $cert.Thumbprint }
if (-not $trusted) {
    $cer = Join-Path $work 'arcdockwin.cer'
    Export-Certificate -Cert $cert -FilePath $cer | Out-Null
    Write-Host 'Confirme o UAC para confiar no certificado do ArcDockWin neste PC...'
    $p = Start-Process certutil.exe -ArgumentList '-addstore', 'TrustedPeople', "`"$cer`"" -Verb RunAs -Wait -PassThru
    if ($p.ExitCode -ne 0) { throw "certutil falhou ($($p.ExitCode))" }
}

$msix = Join-Path $work 'ArcDockWin.msix'
& $makeappx pack /o /nv /d (Join-Path $work 'layout') /p $msix | Out-Null
if ($LASTEXITCODE -ne 0) { throw 'makeappx falhou' }
& $signtool sign /q /fd SHA256 /sha1 $cert.Thumbprint $msix
if ($LASTEXITCODE -ne 0) { throw 'signtool falhou' }

Get-AppxPackage -Name 'ArcDockWin.Local' | Remove-AppxPackage -ErrorAction SilentlyContinue
Add-AppxPackage -Path $msix -ExternalLocation $ExeDir
Get-AppxPackage -Name 'ArcDockWin.Local' | Select-Object Name, Version, Status
Write-Host 'Pronto. Reinicie o ArcDockWin.'
