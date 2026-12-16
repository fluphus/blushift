# Blushift menu OCR helper (Windows.Media.Ocr, Windows PowerShell 5.1+).
#
# Input : -ImagePath <absolute image file>, -LanguageTag <BCP-47 OCR language>,
#         optional -OutputPath <file> (UTF-8 JSON; recommended -- avoids console codepage issues).
# Output: JSON object
#   success: {"ok":true,"language":"en-US","width":1920,"height":1080,
#             "lines":[{"text":"...","words":[{"text":"1","x":10.5,"y":20,"width":18,"height":24}, ...]}, ...]}
#   failure: {"ok":false,"code":"OCR_LANGUAGE_UNAVAILABLE","message":"...","available":[...]?}
# Exit codes: 0 ok, 1 unexpected failure, 3 image missing/invalid, 4 WinRT unavailable,
#             5 unable to write result file, 6 OCR language unavailable.
#
# Notes:
# - Windows PowerShell 5.1 is required: the WinRT projection uses
#   System.Runtime.WindowsRuntime (PowerShell 7 does not provide this assembly).
# - The script is embedded into the Blushift binary and materialized to the app
#   cache at runtime; keep it ASCII-only (PowerShell 5.1 decodes BOM-less scripts
#   with the ANSI code page) and keep the `ok/code/message/lines/words` contract.
param(
    [Parameter(Mandatory = $true)][string]$ImagePath,
    [Parameter(Mandatory = $true)][string]$LanguageTag,
    [string]$OutputPath = ""
)

$ErrorActionPreference = 'Stop'

function Write-JsonResult {
    param([object]$Result, [int]$ExitCode)
    $json = $Result | ConvertTo-Json -Depth 10 -Compress
    if ($OutputPath -ne '') {
        try {
            $parent = [System.IO.Path]::GetDirectoryName($OutputPath)
            if ($parent -and -not (Test-Path -LiteralPath $parent)) {
                [System.IO.Directory]::CreateDirectory($parent) | Out-Null
            }
            $utf8 = New-Object System.Text.UTF8Encoding($false)
            [System.IO.File]::WriteAllText($OutputPath, $json, $utf8)
        } catch {
            [Console]::Error.WriteLine($json)
            exit 5
        }
    } else {
        try {
            $utf8 = New-Object System.Text.UTF8Encoding($false)
            [Console]::OutputEncoding = $utf8
            $OutputEncoding = $utf8
        } catch {
            # Best effort: PowerShell 5.1 console code page may still mangle non-ASCII.
        }
        [Console]::Out.WriteLine($json)
    }
    exit $ExitCode
}

function Fail {
    param([string]$Code, [string]$Message, [int]$ExitCode)
    $payload = [pscustomobject]@{
        ok      = $false
        code    = $Code
        message = $Message
    }
    Write-JsonResult $payload $ExitCode
}

function Await {
    param($WinRtTask, $ResultType)
    $asTask = ([System.WindowsRuntimeSystemExtensions].GetMethods() |
        Where-Object {
            $_.Name -eq 'AsTask' -and
            $_.IsGenericMethodDefinition -and
            $_.GetParameters().Count -eq 1
        } | Select-Object -First 1).MakeGenericMethod($ResultType).Invoke($null, @($WinRtTask))
    $asTask.Wait()
    $asTask.Result
}

# --- Image preflight ---------------------------------------------------------
if (-not (Test-Path -LiteralPath $ImagePath -PathType Leaf)) {
    Fail 'OCR_IMAGE_NOT_FOUND' ("Image not found: {0}" -f $ImagePath) 3
}
$fullImagePath = $null
try {
    $fullImagePath = [System.IO.Path]::GetFullPath($ImagePath)
} catch {
    Fail 'OCR_IMAGE_NOT_FOUND' ("Invalid image path: {0}" -f $ImagePath) 3
}

# --- WinRT projection --------------------------------------------------------
try {
    Add-Type -AssemblyName System.Runtime.WindowsRuntime
    $null = [Windows.Storage.Streams.InMemoryRandomAccessStream, Windows.Storage, ContentType = WindowsRuntime]
    $null = [Windows.Storage.Streams.DataWriter, Windows.Storage, ContentType = WindowsRuntime]
    $null = [Windows.Graphics.Imaging.BitmapDecoder, Windows.Graphics.Imaging, ContentType = WindowsRuntime]
    $null = [Windows.Media.Ocr.OcrEngine, Windows.Foundation, ContentType = WindowsRuntime]
    $null = [Windows.Globalization.Language, Windows.Globalization, ContentType = WindowsRuntime]
} catch {
    Fail 'OCR_WINRT_UNAVAILABLE' ("Windows OCR (WinRT) is unavailable: {0}" -f $_.Exception.Message) 4
}

$availableLanguages = @()
try {
    $availableLanguages = @([Windows.Media.Ocr.OcrEngine]::AvailableRecognizerLanguages |
        ForEach-Object { [string]$_.LanguageTag })
} catch {
    $availableLanguages = @()
}

# --- Language + engine -------------------------------------------------------
try {
    $language = New-Object Windows.Globalization.Language($LanguageTag)
    $engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromLanguage($language)
} catch {
    $engine = $null
}
if ($null -eq $engine) {
    $payload = [pscustomobject]@{
        ok        = $false
        code      = 'OCR_LANGUAGE_UNAVAILABLE'
        message   = ("OCR language is not installed: {0}. Installed: {1}" -f `
                $LanguageTag, ($availableLanguages -join ', '))
        available = @($availableLanguages)
    }
    Write-JsonResult $payload 6
}

# --- Decode + recognize ------------------------------------------------------
# Read bytes with .NET and feed an in-memory WinRT stream: `StorageFile.GetFileFromPathAsync`
# goes through the WinRT file broker, which can reject paths for desktop/sandboxed callers
# ("not in a location the app can access"). The in-memory path has no such restriction.
try {
    $bytes = [System.IO.File]::ReadAllBytes($fullImagePath)
    $stream = New-Object Windows.Storage.Streams.InMemoryRandomAccessStream
    $writer = New-Object Windows.Storage.Streams.DataWriter($stream)
    $writer.WriteBytes($bytes)
    $null = Await ($writer.StoreAsync()) ([UInt32])
    $null = Await ($writer.FlushAsync()) ([Boolean])
    $stream.Seek(0)
    $decoder = Await ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($stream)) ([Windows.Graphics.Imaging.BitmapDecoder])
    $bitmap = Await ($decoder.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])
} catch {
    Fail 'OCR_IMAGE_INVALID' ("Cannot decode image ({0}): {1}" -f $ImagePath, $_.Exception.ToString()) 3
}

try {
    $result = Await ($engine.RecognizeAsync($bitmap)) ([Windows.Media.Ocr.OcrResult])
} catch {
    Fail 'OCR_FAILED' ("Windows OCR failed: {0}" -f $_.Exception.Message) 1
}

$lines = @()
foreach ($line in $result.Lines) {
    $words = @()
    foreach ($word in $line.Words) {
        $rect = $word.BoundingRect
        $words += [pscustomobject]@{
            text   = [string]$word.Text
            x      = [math]::Round([double]$rect.X, 2)
            y      = [math]::Round([double]$rect.Y, 2)
            width  = [math]::Round([double]$rect.Width, 2)
            height = [math]::Round([double]$rect.Height, 2)
        }
    }
    $lines += [pscustomobject]@{
        text  = [string]$line.Text
        words = @($words)
    }
}

$payload = [pscustomobject]@{
    ok       = $true
    language = [string]$LanguageTag
    width    = [int]$bitmap.PixelWidth
    height   = [int]$bitmap.PixelHeight
    lines    = @($lines)
}
Write-JsonResult $payload 0
