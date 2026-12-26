param([string]$OutDir)
$ErrorActionPreference = "Stop"
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$rsa = [System.Security.Cryptography.RSA]::Create(2048)
$req = New-Object System.Security.Cryptography.X509Certificates.CertificateRequest(
    "CN=localhost", $rsa,
    [System.Security.Cryptography.HashAlgorithmName]::SHA256,
    [System.Security.Cryptography.RSASignaturePadding]::Pkcs1)
$san = New-Object System.Security.Cryptography.X509Certificates.SubjectAlternativeNameBuilder
$san.AddDnsName("localhost")
$req.CertificateExtensions.Add($san.Build())
$cert = $req.CreateSelfSigned(
    [DateTimeOffset]::UtcNow.AddDays(-1),
    [DateTimeOffset]::UtcNow.AddDays(3650))
[IO.File]::WriteAllBytes((Join-Path $OutDir "localhost-cert.der"), $cert.RawData)
$p = $rsa.ExportParameters($true)
$json = @{
    modulus = [Convert]::ToBase64String($p.Modulus)
    exponent = [Convert]::ToBase64String($p.Exponent)
    d = [Convert]::ToBase64String($p.D)
    p = [Convert]::ToBase64String($p.P)
    q = [Convert]::ToBase64String($p.Q)
    dp = [Convert]::ToBase64String($p.DP)
    dq = [Convert]::ToBase64String($p.DQ)
    inverseQ = [Convert]::ToBase64String($p.InverseQ)
} | ConvertTo-Json
[IO.File]::WriteAllText((Join-Path $OutDir "localhost-key-params.json"), $json)
