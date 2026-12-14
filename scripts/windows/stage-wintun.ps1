param([Parameter(Mandatory)][string]$Destination)
$ErrorActionPreference = 'Stop'
[IO.Directory]::CreateDirectory($Destination) | Out-Null
Add-Type -AssemblyName System.Net.Http
Add-Type -AssemblyName System.IO.Compression
$client = [Net.Http.HttpClient]::new()
try {
    $bytes = $client.GetByteArrayAsync('https://www.wintun.net/builds/wintun-0.14.1.zip').GetAwaiter().GetResult()
} finally { $client.Dispose() }
$sha = [Security.Cryptography.SHA256]::Create()
try { $digest = [BitConverter]::ToString($sha.ComputeHash($bytes)).Replace('-', '') }
finally { $sha.Dispose() }
if ($digest -ne '07C256185D6EE3652E09FA55C0B673E2624B565E02C4B9091C79CA7D2F24EF51') {
    throw 'Official Wintun archive hash mismatch'
}
$zip = [IO.Compression.ZipArchive]::new([IO.MemoryStream]::new($bytes))
try {
    $files = @{'wintun/bin/amd64/wintun.dll'='wintun.dll'; 'wintun/LICENSE.txt'='wintun-license.txt'}
    foreach ($entry in $files.Keys) {
        $stream = $zip.GetEntry($entry).Open()
        try {
            $output = [IO.File]::Create((Join-Path $Destination $files[$entry]))
            try { $stream.CopyTo($output) } finally { $output.Dispose() }
        } finally { $stream.Dispose() }
    }
} finally { $zip.Dispose() }
