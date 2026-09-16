#Requires -RunAsAdministrator
$ErrorActionPreference = 'Stop'

$package = Join-Path $PSScriptRoot 'virtual-display-package'
$inf = Join-Path $package 'LanFlowVirtualDisplay.inf'
$certificate = Join-Path $package 'IddSampleDriver.cer'

if (-not (Test-Path -LiteralPath $inf)) {
    throw "Driver package not found. Run driver\\build.ps1 first: $package"
}

if (Test-Path -LiteralPath $certificate) {
    Write-Host 'Adding the development certificate to the local test stores...' -ForegroundColor Yellow
    & certutil.exe -addstore -f Root $certificate
    if ($LASTEXITCODE -ne 0) {
        throw 'Could not add the development certificate to the local Root store'
    }
    & certutil.exe -addstore -f TrustedPublisher $certificate
    if ($LASTEXITCODE -ne 0) {
        throw 'Could not add the development certificate to TrustedPublisher'
    }
}

Write-Host 'Installing LanFlow Virtual Display...' -ForegroundColor Cyan
& pnputil.exe /add-driver $inf /install
if ($LASTEXITCODE -ne 0) {
    throw "pnputil failed with exit code $LASTEXITCODE"
}

Write-Host 'Driver package installed. Start lanflow-rust.exe to create the temporary monitor.' -ForegroundColor Green
