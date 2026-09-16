$ErrorActionPreference = 'Stop'

$driverRoot = Join-Path $PSScriptRoot 'lanflow-idd'
$solution = Join-Path $driverRoot 'IddSampleDriver.sln'
$msbuild = 'C:\Program Files\Microsoft Visual Studio\2022\Community\MSBuild\Current\Bin\MSBuild.exe'
$buildOutput = Join-Path $driverRoot 'x64\Release'
$package = Join-Path $PSScriptRoot 'virtual-display-package'

if (-not (Test-Path -LiteralPath $msbuild)) {
    throw "MSBuild not found: $msbuild"
}

& $msbuild $solution /m /p:Configuration=Release /p:Platform=x64 /p:SkipPackageVerification=true /v:minimal
if ($LASTEXITCODE -ne 0) {
    throw "Virtual display driver build failed with exit code $LASTEXITCODE"
}

$packageFiles = @(
    'LanFlowVirtualDisplay.inf',
    'IddSampleDriver.dll',
    'IddSampleDriver.cer'
)
$nestedPackage = Join-Path $buildOutput 'IddSampleDriver'
$catalog = Get-ChildItem -LiteralPath $nestedPackage -Filter '*.cat' -File | Select-Object -First 1
if ($null -eq $catalog) {
    throw "The build did not produce a driver catalog in $nestedPackage"
}

$infverif = 'C:\Program Files (x86)\Windows Kits\10\Tools\10.0.26100.0\x64\infverif.exe'
$inf = Join-Path $buildOutput 'LanFlowVirtualDisplay.inf'
if (Test-Path -LiteralPath $infverif) {
    & $infverif $inf
    if ($LASTEXITCODE -ne 0) {
        throw "INF verification failed with exit code $LASTEXITCODE"
    }
}

New-Item -ItemType Directory -Path $package -Force | Out-Null
foreach ($file in $packageFiles) {
    $source = Join-Path $buildOutput $file
    if (-not (Test-Path -LiteralPath $source)) {
        throw "Missing build output: $source"
    }
    Copy-Item -LiteralPath $source -Destination (Join-Path $package $file) -Force
}
Copy-Item -LiteralPath $catalog.FullName -Destination (Join-Path $package 'LanFlowVirtualDisplay.cat') -Force

Write-Host "LanFlow virtual display package: $package"
Get-ChildItem -LiteralPath $package -File | Select-Object Name,Length
