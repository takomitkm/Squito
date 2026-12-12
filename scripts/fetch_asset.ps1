$ErrorActionPreference = 'Stop'

$assetDirectory = Join-Path $PSScriptRoot '..\assets\sounds'
$assetPath = Join-Path $assetDirectory 'mosquito-whine.wav'
$assetUrl = 'https://sfxmint.com/dl/animal-insect-41.wav'

New-Item -ItemType Directory -Force -Path $assetDirectory | Out-Null
Write-Host "Downloading CC0 mosquito sound from $assetUrl"
Invoke-WebRequest -Uri $assetUrl -OutFile $assetPath

$bytes = [System.IO.File]::ReadAllBytes($assetPath)
$isWave = $bytes.Length -ge 44 -and
    [System.Text.Encoding]::ASCII.GetString($bytes, 0, 4) -eq 'RIFF' -and
    [System.Text.Encoding]::ASCII.GetString($bytes, 8, 4) -eq 'WAVE'

if (-not $isWave) {
    Remove-Item -Force -ErrorAction SilentlyContinue $assetPath
    throw 'Downloaded asset is not a valid RIFF/WAVE file.'
}

Get-Item $assetPath | Format-List FullName, Length
