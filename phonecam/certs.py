"""Automatic Local CA & HTTPS Server TLS certificate generator for LAN WebRTC."""

from __future__ import annotations

import datetime
import ipaddress
import json
import ssl
from pathlib import Path

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import rsa
from cryptography.x509.oid import ExtendedKeyUsageOID, NameOID


def _utc_now() -> datetime.datetime:
    return datetime.datetime.now(datetime.timezone.utc)


def _generate_ca(ca_cert_path: Path, ca_key_path: Path) -> tuple[x509.Certificate, rsa.RSAPrivateKey]:
    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    subject = issuer = x509.Name(
        [
            x509.NameAttribute(NameOID.COMMON_NAME, "PhoneCam Local CA"),
            x509.NameAttribute(NameOID.ORGANIZATION_NAME, "PhoneCam"),
        ]
    )
    now = _utc_now()
    cert = (
        x509.CertificateBuilder()
        .subject_name(subject)
        .issuer_name(issuer)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(days=1))
        .not_valid_after(now + datetime.timedelta(days=3650))
        .add_extension(x509.BasicConstraints(ca=True, path_length=0), critical=True)
        .add_extension(
            x509.KeyUsage(
                digital_signature=True,
                content_commitment=False,
                key_encipherment=False,
                data_encipherment=False,
                key_agreement=False,
                key_cert_sign=True,
                crl_sign=True,
                encipher_only=False,
                decipher_only=False,
            ),
            critical=True,
        )
        .add_extension(
            x509.SubjectKeyIdentifier.from_public_key(key.public_key()),
            critical=False,
        )
        .sign(key, hashes.SHA256())
    )

    ca_key_path.write_bytes(
        key.private_bytes(
            encoding=serialization.Encoding.PEM,
            format=serialization.PrivateFormat.TraditionalOpenSSL,
            encryption_algorithm=serialization.NoEncryption(),
        )
    )
    ca_cert_path.write_bytes(cert.public_bytes(serialization.Encoding.PEM))
    return cert, key


def _load_or_create_ca(cert_dir: Path) -> tuple[x509.Certificate, rsa.RSAPrivateKey]:
    ca_cert_path = cert_dir / "ca.crt"
    ca_key_path = cert_dir / "ca.key"
    if ca_cert_path.exists() and ca_key_path.exists():
        try:
            cert = x509.load_pem_x509_certificate(ca_cert_path.read_bytes())
            key = serialization.load_pem_private_key(ca_key_path.read_bytes(), password=None)
            if cert.not_valid_after_utc > _utc_now() + datetime.timedelta(days=30):
                return cert, key  # type: ignore[return-value]
        except Exception:
            pass
    return _generate_ca(ca_cert_path, ca_key_path)


def _generate_server_cert(
    cert_dir: Path,
    ca_cert: x509.Certificate,
    ca_key: rsa.RSAPrivateKey,
    ips: list[str],
) -> tuple[Path, Path]:
    server_cert_path = cert_dir / "server.crt"
    server_key_path = cert_dir / "server.key"
    san_meta_path = cert_dir / "san.json"

    sorted_ips = sorted(set(ips) | {"127.0.0.1"})

    # Reuse existing server cert if SANs still match and cert is valid
    if server_cert_path.exists() and server_key_path.exists() and san_meta_path.exists():
        try:
            meta = json.loads(san_meta_path.read_text(encoding="utf-8"))
            cert = x509.load_pem_x509_certificate(server_cert_path.read_bytes())
            if (
                meta.get("ips") == sorted_ips
                and cert.not_valid_after_utc > _utc_now() + datetime.timedelta(days=14)
            ):
                return server_cert_path, server_key_path
        except Exception:
            pass

    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    primary_cn = ips[0] if ips else "localhost"
    subject = x509.Name(
        [
            x509.NameAttribute(NameOID.COMMON_NAME, primary_cn),
            x509.NameAttribute(NameOID.ORGANIZATION_NAME, "PhoneCam"),
        ]
    )

    san_entries: list[x509.GeneralName] = [x509.DNSName("localhost")]
    for ip_str in sorted_ips:
        try:
            san_entries.append(x509.IPAddress(ipaddress.ip_address(ip_str)))
        except ValueError:
            pass

    now = _utc_now()
    # Keep validity <= 825 days so iOS Safari accepts it when CA is trusted
    cert = (
        x509.CertificateBuilder()
        .subject_name(subject)
        .issuer_name(ca_cert.subject)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(days=1))
        .not_valid_after(now + datetime.timedelta(days=730))
        .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
        .add_extension(
            x509.KeyUsage(
                digital_signature=True,
                content_commitment=False,
                key_encipherment=True,
                data_encipherment=False,
                key_agreement=False,
                key_cert_sign=False,
                crl_sign=False,
                encipher_only=False,
                decipher_only=False,
            ),
            critical=True,
        )
        .add_extension(
            x509.ExtendedKeyUsage([ExtendedKeyUsageOID.SERVER_AUTH]),
            critical=False,
        )
        .add_extension(x509.SubjectAlternativeName(san_entries), critical=False)
        .add_extension(
            x509.AuthorityKeyIdentifier.from_issuer_public_key(ca_key.public_key()),
            critical=False,
        )
        .sign(ca_key, hashes.SHA256())
    )

    server_key_path.write_bytes(
        key.private_bytes(
            encoding=serialization.Encoding.PEM,
            format=serialization.PrivateFormat.TraditionalOpenSSL,
            encryption_algorithm=serialization.NoEncryption(),
        )
    )
    server_cert_path.write_bytes(cert.public_bytes(serialization.Encoding.PEM))
    san_meta_path.write_text(json.dumps({"ips": sorted_ips}, indent=2), encoding="utf-8")
    return server_cert_path, server_key_path


def ensure_tls_context(cert_dir: Path, ips: list[str]) -> tuple[ssl.SSLContext, Path]:
    """Ensure local CA + server certs exist for given IPs and return (SSLContext, ca_cert_path)."""
    cert_dir.mkdir(parents=True, exist_ok=True)
    ca_cert, ca_key = _load_or_create_ca(cert_dir)
    server_cert_path, server_key_path = _generate_server_cert(cert_dir, ca_cert, ca_key, ips)

    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.minimum_version = ssl.TLSVersion.TLSv1_2
    ctx.load_cert_chain(certfile=str(server_cert_path), keyfile=str(server_key_path))
    return ctx, cert_dir / "ca.crt"
