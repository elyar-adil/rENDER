# Verify the real system fonts required by native CJK metric regressions.
# Microsoft lists YaHei and Arial in the normal Windows font inventory:
# https://learn.microsoft.com/en-us/typography/fonts/windows_11_font_list
# This is an environment check, not a font download or substitution. In
# particular, the optional Hans supplemental package does not guarantee YaHei.
$ErrorActionPreference = 'Stop'
$fontRoot = Join-Path $env:WINDIR 'Fonts'
$missing = @()
foreach ($name in @('arial.ttf', 'msyh.ttc', 'msyhbd.ttc')) {
    $path = Join-Path $fontRoot $name
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        $missing += $path
        continue
    }
    $item = Get-Item -LiteralPath $path
    $sha256 = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
    Write-Output "WINDOWS_FONT_FILE path=$($item.FullName) bytes=$($item.Length) sha256=$sha256"
}
if ($missing.Count -ne 0) {
    throw "Native font test environment lacks genuine Windows system faces: $($missing -join ', ')"
}
