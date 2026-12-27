# Loopback TLS test fixture

`localhost-cert.der` and `localhost-key.der` are a self-signed test
certificate (RSA 2048, PKCS#8 private key, DER) and its private key. The
certificate is valid for ten years and covers:

- `DNS:localhost`
- `IP:127.0.0.1`
- `IP:::1`

They are used only by the in-crate mock WebSocket/TLS server tests. Production
builds never load them: the recorder trusts the bundled `webpki-roots` store
and has no API for injecting a custom root.

Regenerate with OpenSSL 3:

```text
[req]
distinguished_name = dn
x509_extensions = v3
prompt = no
[dn]
CN = localhost
[v3]
subjectAltName = DNS:localhost,IP:127.0.0.1,IP:::1
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature,keyEncipherment
extendedKeyUsage = serverAuth
```

```sh
openssl req -x509 -newkey rsa:2048 -nodes -keyout key.pem -out cert.pem \
  -days 3650 -config openssl.cnf
openssl x509 -in cert.pem -outform DER -out localhost-cert.der
openssl pkcs8 -topk8 -nocrypt -in key.pem -outform DER -out localhost-key.der
```
