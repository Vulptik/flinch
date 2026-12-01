# Converts setup tip recordings into the animated WebP clips and still JPEGs the installer shows.
# Usage: powershell -File scripts/installer-tip-clips.ps1 -Source <folder with screenshot, video,
#        gif and copy-text, each as .mp4 plus a .png still frame>
# Output: 662 x 372 (16:9) clips at 15 fps, looping, lossy quality 70, and 662 x 372 still JPEGs.
# Done shows the whole frame at 378 x 213; Installing shows its middle 662 x 265 (5:2) band at 1x,
# so keep the action inside that band. The four clips together should stay near 3 MB.
param(
    [Parameter(Mandatory = $true)][string]$Source,
    [int]$Fps = 15,
    [int]$Quality = 70
)
$ErrorActionPreference = 'Stop'
$taskRoot = Split-Path -Parent $PSScriptRoot
$output = Join-Path $taskRoot 'crates\installer\assets\tips'
if (-not (Get-Command ffmpeg -ErrorAction SilentlyContinue)) { throw 'ffmpeg with libwebp is required.' }
$clips = @('screenshot', 'video', 'gif', 'copy-text')
foreach ($clip in $clips) {
    foreach ($file in @("$clip.mp4", "$clip.png")) {
        if (-not (Test-Path -LiteralPath (Join-Path $Source $file))) { throw "Missing $(Join-Path $Source $file)" }
    }
}
foreach ($clip in $clips) {
    $recording = Join-Path $Source "$clip.mp4"
    & ffmpeg -v error -y -i $recording -vf "fps=$Fps,scale=662:372:flags=lanczos" -an -c:v libwebp_anim -lossless 0 -q:v $Quality -compression_level 6 -loop 0 (Join-Path $output "$clip.webp")
    if ($LASTEXITCODE -ne 0) { throw "ffmpeg failed for ${clip}: $LASTEXITCODE" }
    & ffmpeg -v error -y -i (Join-Path $Source "$clip.png") -vf 'scale=662:372:flags=lanczos' -q:v 3 (Join-Path $output "$clip.jpg")
    if ($LASTEXITCODE -ne 0) { throw "ffmpeg failed for the $clip still: $LASTEXITCODE" }
}
$total = ($clips | ForEach-Object { (Get-Item -LiteralPath (Join-Path $output "$_.webp")).Length } | Measure-Object -Sum).Sum
Write-Output ('Tip clips written to {0}: {1:N1} MB.' -f $output, ($total / 1MB))
