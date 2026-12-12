# Downloads the Squito test sound from Wikimedia Commons.
# No API key, credential, or cookie is required: the file is served publicly
# by the Wikimedia CDN. Attribution and license are recorded in ASSETS.md.
$ErrorActionPreference = 'Stop'

function Read-UInt16LE {
    param([byte[]]$Bytes, [int]$Offset)
    return [BitConverter]::ToUInt16($Bytes, $Offset)
}

function Read-UInt32LE {
    param([byte[]]$Bytes, [int]$Offset)
    return [BitConverter]::ToUInt32($Bytes, $Offset)
}

# Parses a RIFF/WAVE container and returns its key PCM properties.
# Throws a descriptive error if the bytes are not a usable WAV file.
function Get-WavMetadata {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Path
    )
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    if ($bytes.Length -lt 12) {
        throw 'file is too small to be a WAV file'
    }
    if ([System.Text.Encoding]::ASCII.GetString($bytes, 0, 4) -ne 'RIFF') {
        throw 'missing RIFF magic at start of file'
    }
    if ([System.Text.Encoding]::ASCII.GetString($bytes, 8, 4) -ne 'WAVE') {
        throw 'missing WAVE magic (not a RIFF/WAVE file)'
    }

    # Walk the RIFF chunk list to find the "fmt " and "data" chunks.
    $position = 12
    $fmt = $null
    $dataSize = -1
    while ($position + 8 -le $bytes.Length) {
        $chunkId = [System.Text.Encoding]::ASCII.GetString($bytes, $position, 4)
        $chunkSize = Read-UInt32LE -Bytes $bytes -Offset ($position + 4)
        $chunkStart = $position + 8
        if ($chunkId -eq 'fmt ') {
            if ($chunkSize -lt 16 -or $chunkStart + 16 -gt $bytes.Length) {
                throw 'fmt chunk is truncated'
            }
            $fmt = @{
                AudioFormat   = Read-UInt16LE -Bytes $bytes -Offset $chunkStart
                Channels      = Read-UInt16LE -Bytes $bytes -Offset ($chunkStart + 2)
                SampleRate    = Read-UInt32LE -Bytes $bytes -Offset ($chunkStart + 4)
                ByteRate      = Read-UInt32LE -Bytes $bytes -Offset ($chunkStart + 8)
                BitsPerSample = Read-UInt16LE -Bytes $bytes -Offset ($chunkStart + 14)
            }
        }
        elseif ($chunkId -eq 'data') {
            $dataSize = [Math]::Min($chunkSize, $bytes.Length - $chunkStart)
        }
        if ($chunkId -eq 'data' -and $null -ne $fmt) { break }
        # Chunks are word-aligned (padded to an even byte count).
        $position = $chunkStart + $chunkSize + ($chunkSize % 2)
    }

    if ($null -eq $fmt) { throw 'no fmt chunk found' }
    if ($dataSize -lt 0) { throw 'no data chunk found' }
    if ($fmt.AudioFormat -ne 1) { throw "unsupported WAV audio format $($fmt.AudioFormat) (only PCM is accepted)" }
    if ($fmt.Channels -eq 0) { throw 'WAV file has zero channels' }
    if ($fmt.SampleRate -eq 0) { throw 'WAV file has an invalid sample rate' }
    if ($dataSize -eq 0) { throw 'WAV file contains no audio data' }

    $bytesPerFrame = $fmt.Channels * [Math]::Max(1, [int]($fmt.BitsPerSample / 8))
    $dataFrames = if ($bytesPerFrame -gt 0) { [Math]::Floor($dataSize / $bytesPerFrame) } else { 0 }
    if ($dataFrames -le 0) { throw 'WAV file contains no complete sample frames' }

    $byteRate = $fmt.ByteRate
    if ($byteRate -le 0) {
        $byteRate = $fmt.SampleRate * $bytesPerFrame
    }
    $duration = if ($byteRate -gt 0) { $dataSize / $byteRate } else { 0.0 }

    return @{
        AudioFormat     = $fmt.AudioFormat
        Channels        = $fmt.Channels
        SampleRate      = $fmt.SampleRate
        BitsPerSample   = $fmt.BitsPerSample
        DataSize        = $dataSize
        DataFrames      = [int64]$dataFrames
        DurationSeconds = [double]$duration
    }
}

$assetDirectory = Join-Path $PSScriptRoot '..\assets\sounds'
$assetPath = Join-Path $assetDirectory 'mosquito-whine.wav'
$tempPath = Join-Path $assetDirectory 'mosquito-whine.wav.download'
$assetUrl = 'https://upload.wikimedia.org/wikipedia/commons/e/eb/Wiki_Mosquito.wav'
# Wikimedia's public CDN requests a descriptive User-Agent; identify the project.
$userAgent = 'Squito-CI/0.1 (https://github.com/takomitkm/Squito)'

New-Item -ItemType Directory -Force -Path $assetDirectory | Out-Null
Write-Host "Downloading test sound (CC BY-SA 4.0, Vega16) from $assetUrl"
try {
    Invoke-WebRequest -Uri $assetUrl -OutFile $tempPath -UseBasicParsing -UserAgent $userAgent
}
catch {
    $status = $null
    if ($_.Exception.Response -and $_.Exception.Response.StatusCode) {
        $status = [int]$_.Exception.Response.StatusCode
    }
    $detail = $_.ErrorDetails.Message
    if (-not $detail) { $detail = $_.Exception.Message }
    Remove-Item -Force -ErrorAction SilentlyContinue $tempPath
    throw "Failed to download '$assetUrl' (HTTP ${status}): $detail"
}

try {
    $metadata = Get-WavMetadata -Path $tempPath
}
catch {
    Remove-Item -Force -ErrorAction SilentlyContinue $tempPath
    throw "Downloaded asset from $assetUrl is not a usable RIFF/WAVE file: $($_.Exception.Message)"
}

Move-Item -Force $tempPath $assetPath
$file = Get-Item $assetPath
Write-Host "Saved $($file.FullName)"
Write-Host ("File size: {0:N0} bytes" -f $file.Length)
Write-Host ("Format: {0} channels, {1:N0} Hz, {2}-bit, {3}" -f $metadata.Channels, $metadata.SampleRate, $metadata.BitsPerSample, $metadata.AudioFormat)
Write-Host ("Duration: {0:N3} s ({1:N0} frames of audio data)" -f $metadata.DurationSeconds, $metadata.DataFrames)
