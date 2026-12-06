# Copies the recordings that failing pipeline tests kept in %TEMP% ("Kept … for diagnosis") into
# artifacts/ci-recordings, flat and without dot-folders (upload-artifact skips hidden paths).
$out = (New-Item -ItemType Directory -Force artifacts/ci-recordings).FullName
Get-ChildItem $env:TEMP -Recurse -File -Force -Include *.mp4, *.gif -ErrorAction SilentlyContinue |
  Where-Object { $_.FullName -match '\\(flinch-test-runs|\.tmp[^\\]*)\\' } |
  ForEach-Object {
    # %TEMP% may be an 8.3 short path while FullName is long, so cut at the folder name.
    $name = (($_.FullName -replace '^.*?\\(?=flinch-test-runs\\|\.tmp)', '') -replace '[\\.]+', '_') + $_.Extension
    Copy-Item $_.FullName (Join-Path $out $name)
    Write-Host "Kept $($_.FullName) ($($_.Length) bytes)"
  }
